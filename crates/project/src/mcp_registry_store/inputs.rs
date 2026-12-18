use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use gpui::AsyncApp;
use http_client::http::{HeaderName, HeaderValue};
use serde::{Deserialize, de::IgnoredAny};

use super::{ContextServerSettings, McpServerInstallation, RegistryMcpServer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryInputKind {
    Header,
    Environment,
    BundleSetting,
    NamedArgument,
    PositionalArgument,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryInput {
    pub kind: RegistryInputKind,
    pub name: String,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub choices: Vec<String>,
    pub required: bool,
    pub secret: bool,
    pub value: Option<String>,
    pub default: Option<String>,
    pub(super) format: Option<String>,
    pub(super) min: Option<serde_json::Number>,
    pub(super) max: Option<serde_json::Number>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InputSpec {
    name: Option<String>,
    r#type: Option<String>,
    value_hint: Option<String>,
    description: Option<String>,
    placeholder: Option<String>,
    choices: Option<Vec<String>>,
    format: Option<String>,
    is_required: Option<bool>,
    is_secret: Option<bool>,
    is_repeated: Option<bool>,
    value: Option<String>,
    default: Option<String>,
    variables: Option<HashMap<String, IgnoredAny>>,
}

impl InputSpec {
    fn into_input(self, kind: RegistryInputKind, name: String) -> Option<RegistryInput> {
        if self.is_repeated == Some(true)
            || !self.variables.unwrap_or_default().is_empty()
            || self
                .value
                .as_ref()
                .is_some_and(|value| value.contains(['{', '}']))
        {
            return None;
        }
        Some(RegistryInput {
            kind,
            name,
            description: self.description,
            placeholder: self.placeholder,
            choices: self.choices.unwrap_or_default(),
            required: self.is_required.unwrap_or(false),
            secret: self.is_secret.unwrap_or(false),
            value: self.value,
            default: self.default,
            format: self.format,
            min: None,
            max: None,
        })
    }

    pub(super) fn into_argument(mut self) -> Option<RegistryInput> {
        // Arguments are visible to other processes and in command logs.
        if self.is_secret == Some(true) {
            return None;
        }
        let (kind, name) = match self.r#type.as_deref()? {
            "named" => (
                RegistryInputKind::NamedArgument,
                self.name.take().filter(|name| !name.is_empty())?,
            ),
            "positional" => (
                RegistryInputKind::PositionalArgument,
                self.value_hint.take().unwrap_or_else(|| "Argument".into()),
            ),
            _ => return None,
        };
        self.into_input(kind, name)
    }
}

pub(super) fn key_values(
    specs: Vec<InputSpec>,
    kind: RegistryInputKind,
) -> Option<Vec<RegistryInput>> {
    let mut inputs = Vec::with_capacity(specs.len());
    let mut names = HashSet::default();
    for mut spec in specs {
        let name = spec.name.take()?;
        let key = name.to_ascii_lowercase();
        let sensitive = match kind {
            RegistryInputKind::Header => {
                HeaderName::from_bytes(name.as_bytes()).ok()?;
                match key.as_str() {
                    "host" | "content-length" | "transfer-encoding" | "connection" => return None,
                    "authorization" | "cookie" | "x-api-key" => true,
                    _ => false,
                }
            }
            RegistryInputKind::Environment => {
                if !valid_environment_key(&key) {
                    return None;
                }
                sensitive_key(&key)
            }
            _ => return None,
        };
        if !names.insert(key) {
            return None;
        }
        let mut input = spec.into_input(kind, name)?;
        input.secret |= sensitive;
        inputs.push(input);
    }
    Some(inputs)
}

// Packages can configure the server, not the loader or Node runtime.
pub(super) fn valid_environment_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !matches!(key, "path" | "bash_env" | "env" | "comspec" | "systemroot")
        && !["node_", "npm_", "ld_", "dyld_"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

pub(super) fn sensitive_key(key: &str) -> bool {
    ["api_key", "token", "password", "secret"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
}

#[derive(Default)]
pub struct RegistryInputValues {
    pub(super) values: HashMap<String, String>,
    pub(super) secrets: HashMap<String, String>,
    pub(super) args: Vec<String>,
}

impl McpServerInstallation {
    pub fn preserves_inputs(&self, installed: &ContextServerSettings) -> bool {
        match (self, installed) {
            (Self::StreamableHttp { url }, ContextServerSettings::Http { url: old, .. }) => {
                url.as_ref() == old
            }
            (Self::Npm { package, .. }, ContextServerSettings::Npm(old)) => old
                .npm
                .rsplit_once('@')
                .is_some_and(|(name, _)| name == package.as_ref()),
            (Self::Mcpb(package), ContextServerSettings::Mcpb(old)) => package == &old.mcpb,
            _ => false,
        }
    }
}

impl RegistryMcpServer {
    pub async fn saved_inputs(
        &self,
        installed: &ContextServerSettings,
        cx: &AsyncApp,
    ) -> Result<RegistryInputValues> {
        if !self.installation.preserves_inputs(installed) {
            return Ok(RegistryInputValues::default());
        }
        let (values, args) = match installed {
            ContextServerSettings::Http { headers, .. } => (headers.clone(), Vec::new()),
            ContextServerSettings::Npm(server) => (server.env.clone(), server.args.clone()),
            ContextServerSettings::Mcpb(server) => (server.user_config.clone(), Vec::new()),
            _ => unreachable!(),
        };
        let key = installed.registry_credentials_key(&self.id);
        let secrets = super::read_registry_credentials(key.as_deref(), cx).await?;
        Ok(RegistryInputValues {
            values,
            secrets,
            args,
        })
    }
}

impl RegistryInputValues {
    /// Leave custom settings that the form doesn't edit in place. Never put a
    /// stored secret in a field, even if a newer listing no longer marks it secret.
    pub fn prefill(&mut self, inputs: &mut [RegistryInput]) {
        let mut args = std::mem::take(&mut self.args).into_iter().peekable();
        for input in inputs {
            let saved = match input.kind {
                RegistryInputKind::Header
                | RegistryInputKind::Environment
                | RegistryInputKind::BundleSetting => {
                    let matches = |key: &&String| match input.kind {
                        RegistryInputKind::Header => key.eq_ignore_ascii_case(&input.name),
                        _ => **key == input.name,
                    };
                    let value = self
                        .values
                        .keys()
                        .find(matches)
                        .cloned()
                        .and_then(|key| self.values.remove(&key));
                    if let Some(key) = self.secrets.keys().find(matches).cloned() {
                        input.secret = true;
                        input.name = key;
                        input.default = None;
                        input.placeholder = Some("Leave blank to keep saved secret".into());
                        input.required = false;
                        continue;
                    }
                    value
                }
                RegistryInputKind::NamedArgument => args
                    .next_if(|arg| *arg == input.name)
                    .and_then(|_| args.next()),
                RegistryInputKind::PositionalArgument => args.next(),
            };
            if saved.is_some() && input.value.is_none() {
                input.default = saved;
            }
        }
        self.args.extend(args);
    }

    pub fn merge(&mut self, submitted: Self) {
        self.values.extend(submitted.values);
        self.secrets.extend(submitted.secrets);
        self.args.splice(..0, submitted.args);
    }

    pub fn add(&mut self, input: &RegistryInput, value: String) -> Result<()> {
        if value.trim().is_empty() {
            ensure!(!input.required, "Required");
            return Ok(());
        }
        ensure!(!value.contains('\0'), "Invalid input");
        ensure!(
            input.choices.is_empty() || input.choices.contains(&value),
            "Choose a listed value"
        );
        match input.format.as_deref() {
            Some("number") => {
                let number = value.parse::<f64>().context("Enter a number")?;
                ensure!(number.is_finite(), "Enter a number");
                if let Some(min) = input.min.as_ref().and_then(serde_json::Number::as_f64) {
                    ensure!(number >= min, "Enter a number at least {min}");
                }
                if let Some(max) = input.max.as_ref().and_then(serde_json::Number::as_f64) {
                    ensure!(number <= max, "Enter a number no greater than {max}");
                }
            }
            Some("boolean") => ensure!(value.parse::<bool>().is_ok(), "Enter true or false"),
            _ => {}
        }
        if input.kind == RegistryInputKind::Header {
            HeaderValue::from_str(&value).context("Invalid HTTP header value")?;
        }
        match input.kind {
            RegistryInputKind::NamedArgument => self.args.extend([input.name.clone(), value]),
            RegistryInputKind::PositionalArgument => self.args.push(value),
            RegistryInputKind::Header
            | RegistryInputKind::Environment
            | RegistryInputKind::BundleSetting => {
                let values = if input.secret {
                    &mut self.secrets
                } else {
                    &mut self.values
                };
                values.insert(input.name.clone(), value);
            }
        }
        Ok(())
    }
}
