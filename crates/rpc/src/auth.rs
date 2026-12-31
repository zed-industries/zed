use anyhow::{Context as _, Result};
use base64::prelude::*;
use getrandom::SysRng;
use rand::prelude::*;
use rsa::pkcs1::{DecodeRsaPublicKey, EncodeRsaPublicKey};
use rsa::sha2::Sha256;
use std::convert::TryFrom;

pub struct PublicKey(rsa::PublicKey);

pub struct PrivateKey(rsa::PrivateKey);

/// Generate a public and private key for asymmetric encryption.
pub fn keypair() -> Result<(PublicKey, PrivateKey)> {
    let bits = 2048;
    let private_key = rsa::PrivateKey::new(&mut SysRng, bits)?;
    let public_key = private_key.to_public_key();
    Ok((PublicKey(public_key), PrivateKey(private_key)))
}

/// Generate a random 64-character base64 string.
pub fn random_token() -> String {
    let mut rng = rand::rng();
    let mut token_bytes = [0; 48];
    for byte in token_bytes.iter_mut() {
        *byte = rng.random();
    }
    BASE64_URL_SAFE.encode(token_bytes)
}

impl PrivateKey {
    /// Decrypt a base64url-encoded RSA-OAEP-SHA256 access token.
    pub fn decrypt_string(&self, encrypted_string: &str) -> Result<String> {
        let encrypted_bytes = BASE64_URL_SAFE
            .decode(encrypted_string)
            .context("failed to base64-decode encrypted string")?;
        let bytes = self
            .0
            .oaep_decrypt::<Sha256>(&encrypted_bytes)
            .context("failed to decrypt string with private key")?;
        let string = String::from_utf8(bytes).context("decrypted content was not valid utf8")?;
        Ok(string)
    }
}

impl TryFrom<PublicKey> for String {
    type Error = anyhow::Error;
    fn try_from(key: PublicKey) -> Result<Self> {
        let bytes = key
            .0
            .to_pkcs1_der()
            .context("failed to serialize public key")?;
        let string = BASE64_URL_SAFE.encode(&bytes);
        Ok(string)
    }
}

impl TryFrom<String> for PublicKey {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        let bytes = BASE64_URL_SAFE
            .decode(&value)
            .context("failed to base64-decode public key string")?;
        let key =
            Self(rsa::PublicKey::from_pkcs1_der(&bytes).context("failed to parse public key")?);
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_encrypt_and_decrypt_token() -> Result<()> {
        let (public, private) = keypair()?;
        let public_string = String::try_from(public)?;

        // Match Cloud's native sign-in response.
        let public = PublicKey::try_from(public_string)?;
        let token = random_token();
        let ciphertext = public.0.oaep_encrypt::<Sha256>(token.as_bytes())?;
        let encrypted_token = BASE64_URL_SAFE.encode(ciphertext);
        assert_eq!(token.len(), 64);

        let decrypted_token = private.decrypt_string(&encrypted_token)?;
        assert_eq!(decrypted_token, token);
        Ok(())
    }

    #[test]
    fn test_decrypt_string_rejects_pkcs1_v15() -> Result<()> {
        let (public, private) = keypair()?;
        let ciphertext = public.0.pkcs1v15_encrypt(b"token")?;
        assert!(
            private
                .decrypt_string(&BASE64_URL_SAFE.encode(ciphertext))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn test_encode_and_decode_base64_public_key() {
        // A base64-encoded public key.
        //
        // We're using a literal string to ensure that encoding and decoding works across differences in implementations.
        let encoded_public_key = "MIGJAoGBAMPvufou8wOuUIF1Wlkbtn0ZMM9nC55QJ06nTZvgMfZv5esFVU9-cQO_JC1P9ZoEcMDJweFERnQuQLqzsrMDLFbkdgL128ZU43WOLiQraxaICFIZsPUeTtWMKp2D5bPWsNxs-lnCma7vCAry6fpXuj5AKQdk7cTZJNucgvZQ0uUfAgMBAAE=".to_string();

        // Make sure we can parse the public key.
        let public_key = PublicKey::try_from(encoded_public_key.clone()).unwrap();

        // Make sure we re-encode to the same format.
        assert_eq!(encoded_public_key, String::try_from(public_key).unwrap());
    }

    #[test]
    fn test_tokens_are_always_url_safe() -> Result<()> {
        for _ in 0..5 {
            let token = random_token();
            let (public_key, _) = keypair()?;
            let public_key_str = String::try_from(public_key)?;

            assert_printable(&token);
            assert_printable(&public_key_str);
        }
        Ok(())
    }

    fn assert_printable(token: &str) {
        for c in token.chars() {
            assert!(
                c.is_ascii_graphic(),
                "token {:?} has non-printable char {}",
                token,
                c
            );
            assert_ne!(c, '/', "token {:?} is not URL-safe", token);
            assert_ne!(c, '&', "token {:?} is not URL-safe", token);
        }
    }
}
