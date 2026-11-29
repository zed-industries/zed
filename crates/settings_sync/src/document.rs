use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result};
use cloud_api_client::SyncedSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use settings_content::{
    PlatformOverrides, ReleaseChannelOverrides, RootUserSettings as _, UserSettingsContent,
};
use settings_json::parse_json_with_comments;

use crate::classifier::DocumentClassifier;
use crate::merge::{
    Change, Conflict, ENABLED_KEY, EXCLUDE_KEY, Exclusions, Node, SETTINGS_SYNC_KEY, agreed,
    apply_to_text, canonical, diff, get_in, invalid_exclusion, merge, merged_exclude_list,
    parse_document, replace, set_in, target, view,
};

/// Raise when the built-in exclusions change, and by the number of removed entries when
/// migrations are removed from the migrator: the schema epoch must never go down.
pub(crate) const SCHEMA_EPOCH_BUMPS: u64 = 0;

pub(crate) const BUILT_IN_SETTINGS_EXCLUSIONS: &[&[&str]] = &[
    &[SETTINGS_SYNC_KEY, ENABLED_KEY],
    &["proxy"],
    &["edit_predictions", "copilot", "proxy"],
    &["edit_predictions", "copilot", "proxy_no_verify"],
    &["server_url"],
    &["credentials_url"],
    &["ssh_connections"],
    &["wsl_connections"],
    &["dev_container_connections"],
    &["audio", "experimental.input_audio_device"],
    &["audio", "experimental.output_audio_device"],
    &["terminal", "env"],
    &["lsp", "*", "binary", "env"],
    &["dap", "*", "env"],
    &["context_servers", "*", "env"],
    &["context_servers", "*", "command", "env"],
    &["context_servers", "*", "headers"],
    &["context_servers", "*", "oauth"],
    &["context_servers", "*", "settings"],
    &["agent_servers", "*", "env"],
    &["agent", "sandbox_permissions"],
    &["agent", "tool_permissions"],
    &["language_models", "*", "api_key"],
    &["language_models", "*", "custom_headers"],
    &[
        "language_models",
        "openai_compatible",
        "*",
        "custom_headers",
    ],
    &[
        "language_models",
        "anthropic_compatible",
        "*",
        "custom_headers",
    ],
];

/// What the sync needs to know about one kind of document: how its tree is keyed, which of its
/// paths stay on the device, and how its shape changes between versions of Zed.
pub struct DocumentSpec {
    /// Clients with a lower epoch cannot read the document and must update first.
    pub schema_epoch: u64,
    pub(crate) classifier: DocumentClassifier,
    pub(crate) built_in_exclusions: Exclusions,
    pub(crate) migrate: fn(&str) -> Result<Option<String>>,
    /// Whether Zed can load a text of this kind at all.
    /// Some wrong values make Zed drop the whole settings file, on every device that has them.
    pub(crate) is_loadable: fn(&str) -> bool,
}

impl DocumentSpec {
    pub fn user_settings() -> &'static Self {
        static USER_SETTINGS: LazyLock<DocumentSpec> = LazyLock::new(|| {
            let mut generator = schemars::generate::SchemaSettings::draft2019_09().into_generator();
            let schema = generator
                .root_schema_for::<UserSettingsContent>()
                .to_value();
            DocumentSpec {
                schema_epoch: DocumentSpec::user_settings_schema_epoch(),
                classifier: DocumentClassifier::new(schema),
                built_in_exclusions: built_in_settings_exclusions(),
                migrate: migrator::migrate_settings,
                is_loadable: |text| UserSettingsContent::parse_json(text).0.is_some(),
            }
        });
        &USER_SETTINGS
    }

    /// The schema epoch of [`Self::user_settings`], without building the settings schema.
    pub fn user_settings_schema_epoch() -> u64 {
        migrator::settings_migrations_count() as u64 + SCHEMA_EPOCH_BUMPS
    }

    pub fn exclusions(&self, exclude_list: Option<&Value>) -> Exclusions {
        self.built_in_exclusions.clone().with_list(exclude_list)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncBase {
    pub version: u64,
    pub schema_epoch: u64,
    pub doc: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstSyncChoice {
    Merge,
    KeepCloud,
    KeepLocal,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FirstSyncOption {
    pub choice: FirstSyncChoice,
    pub local_changes: Vec<Change>,
    pub cloud_changes: Vec<Change>,
}

/// An approval is valid for exactly the preview it was given for.
#[derive(Clone, Debug, PartialEq)]
pub struct FirstSyncPreview {
    pub group_id: String,
    pub options: Vec<FirstSyncOption>,
    local: Value,
    remote: Value,
}

pub struct PlanInput<'a> {
    pub spec: &'a DocumentSpec,
    pub group_id: &'a str,
    pub local_text: &'a str,
    pub base: Option<&'a SyncBase>,
    pub remote: Option<&'a SyncedSettings>,
    pub approved: Option<&'a (Arc<FirstSyncPreview>, FirstSyncChoice)>,
}

pub enum Plan {
    Choose(Arc<FirstSyncPreview>),
    Sync(SyncPlan),
}

#[derive(Debug)]
pub struct SyncPlan {
    pub merged: Value,
    pub exclusions: Vec<String>,
    pub upload: bool,
    /// The base to keep if the upload reaches the cloud and the cycle ends before the
    /// settings file took `merged`. `None` for a first sync: that one starts over.
    pub agreed_base: Option<Value>,
    pub new_local_text: Option<String>,
    pub conflicts: Vec<Conflict>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("the synced settings were written by a newer version of Zed")]
    UpdateRequired,
    #[error("the settings file holds deprecated settings")]
    MigrationRequired,
    #[error("Zed cannot read the settings file: {0}")]
    Unreadable(String),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub fn plan(input: PlanInput) -> Result<Plan, PlanError> {
    let PlanInput {
        spec,
        group_id,
        local_text,
        base,
        remote,
        approved,
    } = input;
    let local = parse_local(spec, local_text)?;
    let remote_doc = remote
        .map(|remote| at_current_epoch(spec, remote.schema_epoch, &remote.doc))
        .transpose()?;
    // An exclusion that this Zed cannot apply may come from a newer one: what it keeps off the
    // cloud is unknown here, so nothing is uploaded.
    if let Some(problem) = remote_doc.as_ref().and_then(invalid_exclusion) {
        return Err(PlanError::Invalid(format!(
            "the synced settings of this group: {problem}"
        )));
    }
    // Without a cloud copy there is nothing the base could tell apart from a local edit.
    let base_doc = base
        .filter(|_| remote.is_some())
        .map(|base| at_current_epoch(spec, base.schema_epoch, &base.doc))
        .transpose()?;

    let exclude_list = merged_exclude_list(base_doc.as_ref(), &local, remote_doc.as_ref());
    let exclusions = spec.exclusions(exclude_list.as_ref());
    let root = Node::root(&spec.classifier, &exclusions);
    let local_view = view(&root, &local);
    let remote_view = remote_doc.as_ref().map(|remote| view(&root, remote));
    let base_view = base_doc.as_ref().map(|base| view(&root, base));

    let (merged, mut conflicts) = match (&base_view, &remote_view) {
        (Some(base_view), _) => merge(&root, Some(base_view), &local_view, remote_view.as_ref()),
        (None, None) => (local_view.clone(), Vec::new()),
        (None, Some(remote_view)) if *remote_view == local_view => (local_view.clone(), Vec::new()),
        (None, Some(remote_view)) => {
            let preview = FirstSyncPreview::new(&root, group_id, &local, &local_view, remote_view);
            match approved {
                Some((approved, choice)) if **approved == preview => {
                    first_sync(&root, *choice, &local_view, remote_view)
                }
                _ => return Ok(Plan::Choose(Arc::new(preview))),
            }
        }
    };

    let (target_doc, settled) = settle(&root, &local, &merged);
    for kept_local in diff(&root, &merged, &settled) {
        log::warn!(
            "settings sync: kept this device's {}, which holds excluded settings",
            kept_local.path
        );
        conflicts.retain(|conflict| conflict.path != kept_local.path);
    }
    let merged = settled;
    let new_local_text = if target_doc == local {
        None
    } else {
        Some(edited_text(spec, local_text, &local, &target_doc)?)
    };
    Ok(Plan::Sync(SyncPlan {
        // A float does not always read back as it was written, hence the same form on both sides.
        upload: remote.is_none_or(|remote| canonical(&remote.doc) != merged),
        agreed_base: base_view
            .as_ref()
            .map(|base_view| agreed(&root, base_view, &local_view, &merged)),
        merged,
        exclusions: exclusions.pointers(),
        new_local_text: new_local_text.filter(|new_text| new_text != local_text),
        conflicts,
    }))
}

/// The settings text in which the conflict's path holds the local value again, or `None` when
/// the path no longer holds the value that won.
pub fn reverted_text(
    spec: &DocumentSpec,
    local_text: &str,
    conflict: &Conflict,
) -> Result<Option<String>, PlanError> {
    let local = parse_local(spec, local_text)?;
    let exclusions = spec.exclusions(get_in(&local, &[SETTINGS_SYNC_KEY, EXCLUDE_KEY]));
    let root = Node::root(&spec.classifier, &exclusions);
    let mut desired = view(&root, &local);
    if get_in(&desired, conflict.path.segments()) != conflict.remote.as_ref() {
        return Ok(None);
    }
    set_in(
        &mut desired,
        conflict.path.segments(),
        conflict.local.clone(),
    );
    let target_doc = target(&root, &local, &desired);
    Ok(Some(edited_text(spec, local_text, &local, &target_doc)?))
}

/// Excluded values stay, and no exclusion of the settings file is dropped.
pub fn restored_text(
    spec: &DocumentSpec,
    local_text: &str,
    schema_epoch: u64,
    revision: &Value,
) -> Result<String, PlanError> {
    let local = parse_local(spec, local_text)?;
    let revision = at_current_epoch(spec, schema_epoch, revision)?;
    let exclude_list = merged_exclude_list(None, &local, Some(&revision));
    let exclusions = spec.exclusions(exclude_list.as_ref());
    let root = Node::root(&spec.classifier, &exclusions);
    let mut desired = view(&root, &revision);
    set_in(
        &mut desired,
        &[SETTINGS_SYNC_KEY, EXCLUDE_KEY],
        exclude_list,
    );
    let target_doc = target(&root, &local, &desired);
    edited_text(spec, local_text, &local, &target_doc)
}

/// Extends `settings_sync.exclude` of migrated user settings by the paths to which the
/// migration moved excluded values, so that an update of Zed does not start to upload them.
pub fn keep_exclusions_through_migration(
    original_text: &str,
    migrated_text: String,
) -> Result<String> {
    let exclude_path = [SETTINGS_SYNC_KEY, EXCLUDE_KEY];
    let (Ok(original), Ok(migrated)) = (
        parse_document(original_text),
        parse_document(&migrated_text),
    ) else {
        return Ok(migrated_text);
    };
    let Some(exclude_list) = get_in(&original, &exclude_path)
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
    else {
        return Ok(migrated_text);
    };

    let spec = DocumentSpec::user_settings();
    let nothing_excluded = Exclusions::default();
    let user_exclusions = nothing_excluded
        .clone()
        .with_list(get_in(&original, &exclude_path));
    let everything = Node::root(&spec.classifier, &nothing_excluded);
    let unexcluded = Node::root(&spec.classifier, &user_exclusions);
    // Migrate the settings once with and once without their excluded values: where the
    // results differ outside the exclusions, the migration moved an excluded value there.
    let with_excluded = migrate_doc(spec, &view(&everything, &original))?;
    let without_excluded = migrate_doc(spec, &view(&unexcluded, &original))?;
    let moved = diff(
        &unexcluded,
        &view(&unexcluded, &without_excluded),
        &view(&unexcluded, &with_excluded),
    )
    .into_iter()
    .filter(|change| change.after.is_some())
    .map(|change| Value::String(change.path.to_string()))
    .filter(|pointer| !exclude_list.contains(pointer))
    .collect::<Vec<_>>();
    if moved.is_empty() {
        return Ok(migrated_text);
    }

    let mut extended = migrated.clone();
    let list = exclude_list.iter().cloned().chain(moved).collect();
    set_in(&mut extended, &exclude_path, Some(Value::Array(list)));
    apply_to_text(&migrated_text, &migrated, &extended)
}

impl FirstSyncPreview {
    fn new(
        root: &Node,
        group_id: &str,
        local_document: &Value,
        local: &Value,
        remote: &Value,
    ) -> Self {
        let choices = [
            FirstSyncChoice::Merge,
            FirstSyncChoice::KeepCloud,
            FirstSyncChoice::KeepLocal,
        ];
        Self {
            group_id: group_id.to_owned(),
            options: choices
                .into_iter()
                .map(|choice| {
                    let (merged, _) = first_sync(root, choice, local, remote);
                    let (_, merged) = settle(root, local_document, &merged);
                    FirstSyncOption {
                        choice,
                        local_changes: diff(root, local, &merged),
                        cloud_changes: diff(root, remote, &merged),
                    }
                })
                .collect(),
            local: local.clone(),
            remote: remote.clone(),
        }
    }
}

fn first_sync(
    root: &Node,
    choice: FirstSyncChoice,
    local: &Value,
    remote: &Value,
) -> (Value, Vec<Conflict>) {
    match choice {
        FirstSyncChoice::Merge => merge(root, None, local, Some(remote)),
        FirstSyncChoice::KeepCloud => (replace(remote, local), Vec::new()),
        FirstSyncChoice::KeepLocal => (replace(local, remote), Vec::new()),
    }
}

/// Whether the settings text turns settings sync on, if a sync can read the text at all.
///
/// The switch is read from the text that is merged, because the settings store keeps the
/// last settings it could read when the file is deleted, emptied or broken.
pub fn check_local(local_text: &str) -> Result<bool, PlanError> {
    let is_switched_on = |local: &Value| {
        get_in(local, &[SETTINGS_SYNC_KEY, ENABLED_KEY]) == Some(&Value::Bool(true))
    };
    match parse_valid(local_text) {
        Ok(local) => Ok(is_switched_on(&local)),
        // Zed reads such a file, and with it the switch: off needs no fix of the file.
        Err(PlanError::Invalid(problem)) => {
            let is_on = parse_json_with_comments::<Value>(local_text)
                .is_ok_and(|local| is_switched_on(&local));
            if is_on {
                Err(PlanError::Invalid(problem))
            } else {
                Ok(false)
            }
        }
        Err(error) => Err(error),
    }
}

/// The settings text after the edit that makes it hold `target_doc`.
fn edited_text(
    spec: &DocumentSpec,
    local_text: &str,
    local: &Value,
    target_doc: &Value,
) -> Result<String, PlanError> {
    let edited = apply_to_text(local_text, local, target_doc).map_err(|error| {
        PlanError::Invalid(format!(
            "the settings file cannot take the synced settings: {error:#}"
        ))
    })?;
    if !(spec.is_loadable)(&edited) {
        return Err(PlanError::Invalid(String::from(
            "the synced settings hold a value that this Zed cannot load, \
             correct that value or update this Zed",
        )));
    }
    Ok(edited)
}

/// The settings file's document after it took `merged`, and what sync sees in it.
/// That is `merged`, except where the file keeps excluded settings that `merged` has no
/// room for; the cloud then gets what the file holds.
fn settle(root: &Node, local: &Value, merged: &Value) -> (Value, Value) {
    let target_doc = target(root, local, merged);
    let settled = view(root, &target_doc);
    (target_doc, settled)
}

fn parse_local(spec: &DocumentSpec, local_text: &str) -> Result<Value, PlanError> {
    let local = parse_valid(local_text)?;
    if (spec.migrate)(local_text)?.is_some() {
        return Err(PlanError::MigrationRequired);
    }
    if !(spec.is_loadable)(local_text) {
        return Err(PlanError::Unreadable(String::from(
            "a value has a type that makes Zed drop the whole file",
        )));
    }
    Ok(local)
}

fn parse_valid(local_text: &str) -> Result<Value, PlanError> {
    let local = parse_document(local_text).map_err(|error| {
        // Zed reads a file with a key that is there twice; a sync cannot edit such a file.
        if parse_json_with_comments::<Value>(local_text).is_ok() {
            PlanError::Invalid(format!("the settings file is not valid: {error:#}"))
        } else {
            PlanError::Unreadable(format!("{error:#}"))
        }
    })?;
    match invalid_exclusion(&local) {
        Some(problem) => Err(PlanError::Invalid(problem)),
        None => Ok(local),
    }
}

fn at_current_epoch(
    spec: &DocumentSpec,
    schema_epoch: u64,
    doc: &Value,
) -> Result<Value, PlanError> {
    if schema_epoch > spec.schema_epoch {
        return Err(PlanError::UpdateRequired);
    }
    if schema_epoch == spec.schema_epoch {
        return Ok(doc.clone());
    }
    Ok(migrate_doc(spec, doc)?)
}

fn migrate_doc(spec: &DocumentSpec, doc: &Value) -> Result<Value> {
    // In one order of keys on every device: where a migration meets the new name of a
    // setting next to the old one, the order decides which value stays.
    let mut sorted = doc.clone();
    sorted.sort_all_objects();
    let text = serde_json::to_string_pretty(&sorted).context("serializing a synced document")?;
    match (spec.migrate)(&text)? {
        // Read as Zed reads its settings: a migration can meet the new name of a setting
        // next to the old one, and the text of a synced document is never edited.
        Some(migrated) => parse_json_with_comments::<Value>(&migrated)
            .context("parsing a migrated synced document"),
        None => Ok(doc.clone()),
    }
}

fn built_in_settings_exclusions() -> Exclusions {
    let override_keys = ReleaseChannelOverrides::OVERRIDE_KEYS
        .iter()
        .chain(PlatformOverrides::OVERRIDE_KEYS);
    let prefixes = override_keys
        .map(|key| Vec::from([*key]))
        .chain([Vec::new(), Vec::from(["profiles", "*", "settings"])]);
    Exclusions::from_patterns(prefixes.flat_map(|prefix| {
        BUILT_IN_SETTINGS_EXCLUSIONS
            .iter()
            .map(move |exclusion| prefix.iter().chain(exclusion.iter()).copied().collect())
    }))
}
