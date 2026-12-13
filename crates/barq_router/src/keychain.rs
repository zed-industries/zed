use crate::error::RouterError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Abstraction over OS Keychain / Secret Service / encrypted vault storage.
pub trait CredentialBackend {
    fn write(&mut self, service: &str, account: &str, secret: &str) -> Result<(), RouterError>;
    fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError>;
    fn delete(&mut self, service: &str, account: &str) -> Result<(), RouterError>;
}

/// Fail-loud credential store that performs mandatory read-back verification after every write,
/// preventing silent credential loss (Zed #64756) when OS secret services are absent or misbehaving.
pub struct VerifiedCredentialStore<B: CredentialBackend> {
    backend: B,
}

impl<B: CredentialBackend> VerifiedCredentialStore<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn store_and_verify(
        &mut self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), RouterError> {
        if secret.is_empty() {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "refusing to store empty credential".to_string(),
            });
        }

        self.backend.write(service, account, secret)?;
        let read_back = self.backend.read(service, account)?;
        match read_back {
            Some(ref stored) if stored == secret => Ok(()),
            Some(_) => Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "read-back value mismatched written secret".to_string(),
            }),
            None => Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail:
                    "write reported success but read-back returned None (missing Secret Service)"
                        .to_string(),
            }),
        }
    }

    pub fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError> {
        self.backend.read(service, account)
    }

    pub fn delete(&mut self, service: &str, account: &str) -> Result<(), RouterError> {
        self.backend.delete(service, account)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEntry {
    cipher_hex: String,
    mac_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct VaultFile {
    entries: BTreeMap<String, VaultEntry>,
}

/// Opt-in local file vault fallback with 0600 permissions and SHA-256 stream-masking + MAC
/// for headless/Linux environments lacking `org.freedesktop.secrets`.
#[derive(Debug, Clone)]
pub struct LocalVaultFallback {
    path: PathBuf,
    master_key: [u8; 32],
}

impl LocalVaultFallback {
    pub fn open(path: impl AsRef<Path>, passphrase: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"barq-local-vault-v1:");
        hasher.update(passphrase.as_bytes());
        let master_key: [u8; 32] = hasher.finalize().into();
        Self {
            path: path.as_ref().to_path_buf(),
            master_key,
        }
    }

    fn load_file(&self) -> Result<VaultFile, RouterError> {
        if !self.path.is_file() {
            return Ok(VaultFile::default());
        }
        let raw = fs::read_to_string(&self.path)?;
        if raw.trim().is_empty() {
            return Ok(VaultFile::default());
        }
        Ok(serde_json::from_str(&raw)?)
    }

    fn save_file(&self, vault: &VaultFile) -> Result<(), RouterError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(vault)?;
        fs::write(&self.path, encoded)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(&self.path, perms)?;
        }
        Ok(())
    }

    fn entry_key(service: &str, account: &str) -> String {
        format!("{service}::{account}")
    }

    fn xor_stream(&self, entry_key: &str, bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len());
        let mut counter: u64 = 0;
        let mut offset = 0usize;
        while offset < bytes.len() {
            let mut hasher = Sha256::new();
            hasher.update(self.master_key);
            hasher.update(entry_key.as_bytes());
            hasher.update(counter.to_le_bytes());
            let block: [u8; 32] = hasher.finalize().into();
            let take = (bytes.len() - offset).min(32);
            for idx in 0..take {
                output.push(bytes[offset + idx] ^ block[idx]);
            }
            offset += take;
            counter += 1;
        }
        output
    }

    fn compute_mac(&self, entry_key: &str, cipher: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.master_key);
        hasher.update(entry_key.as_bytes());
        hasher.update(cipher);
        hex::encode(hasher.finalize())
    }
}

impl CredentialBackend for LocalVaultFallback {
    fn write(&mut self, service: &str, account: &str, secret: &str) -> Result<(), RouterError> {
        let mut vault = self.load_file()?;
        let key = Self::entry_key(service, account);
        let cipher = self.xor_stream(&key, secret.as_bytes());
        let mac_hex = self.compute_mac(&key, &cipher);
        vault.entries.insert(
            key,
            VaultEntry {
                cipher_hex: hex::encode(cipher),
                mac_hex,
            },
        );
        self.save_file(&vault)
    }

    fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError> {
        let vault = self.load_file()?;
        let key = Self::entry_key(service, account);
        let Some(entry) = vault.entries.get(&key) else {
            return Ok(None);
        };
        let cipher = hex::decode(&entry.cipher_hex).map_err(|err| {
            RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!("corrupt vault hex: {err}"),
            }
        })?;
        let expected_mac = self.compute_mac(&key, &cipher);
        if expected_mac != entry.mac_hex {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "vault MAC verification failed".to_string(),
            });
        }
        let plain = self.xor_stream(&key, &cipher);
        let text =
            String::from_utf8(plain).map_err(|err| RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!("invalid utf8 in vault entry: {err}"),
            })?;
        Ok(Some(text))
    }

    fn delete(&mut self, service: &str, account: &str) -> Result<(), RouterError> {
        let mut vault = self.load_file()?;
        vault.entries.remove(&Self::entry_key(service, account));
        self.save_file(&vault)
    }
}
