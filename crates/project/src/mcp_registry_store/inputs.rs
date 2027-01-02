use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use http_client::http::{HeaderName, HeaderValue};
use serde::{Deserialize, de::IgnoredAny};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryInputKind {
    Header,
    Environment,
    NamedArgument,
    PositionalArgument,
}

#[derive(Clone, Debug)]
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
    format: Option<String>,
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
                // The registry can configure the server, not the loader or Node runtime.
                if key.is_empty()
                    || !key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    || matches!(
                        key.as_str(),
                        "path" | "bash_env" | "env" | "comspec" | "systemroot"
                    )
                    || ["node_", "npm_", "ld_", "dyld_"]
                        .iter()
                        .any(|prefix| key.starts_with(prefix))
                {
                    return None;
                }
                ["api_key", "token", "password", "secret"]
                    .iter()
                    .any(|suffix| key.ends_with(suffix))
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

#[derive(Default)]
pub struct RegistryInputValues {
    pub(super) values: HashMap<String, String>,
    pub(super) secrets: HashMap<String, String>,
    pub(super) args: Vec<String>,
}

impl RegistryInputValues {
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
            Some("number") => ensure!(
                value.parse::<f64>().is_ok_and(f64::is_finite),
                "Enter a number"
            ),
            Some("boolean") => ensure!(value.parse::<bool>().is_ok(), "Enter true or false"),
            _ => {}
        }
        if input.kind == RegistryInputKind::Header {
            HeaderValue::from_str(&value).context("Invalid HTTP header value")?;
        }
        match input.kind {
            RegistryInputKind::NamedArgument => self.args.extend([input.name.clone(), value]),
            RegistryInputKind::PositionalArgument => self.args.push(value),
            RegistryInputKind::Header | RegistryInputKind::Environment => {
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
