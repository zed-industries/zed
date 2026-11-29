use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result, anyhow};
use cloud_api_client::SyncedSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use settings_content::{
    ParseStatus, PlatformOverrides, ReleaseChannelOverrides, RootUserSettings as _,
    UserSettingsContent,
};
use settings_json::parse_json_with_comments;

use crate::classifier::DocumentClassifier;
use crate::merge::{
    Change, Conflict, ENABLED_KEY, EXCLUDE_KEY, EXCLUDE_LIST_PATH, Exclusions, Node,
    SETTINGS_SYNC_KEY, agreed, apply_to_text, diff, get_in, invalid_exclusion, merge,
    merged_exclude_list, parse_document, replace, set_in, strip_as_the_cloud_does, target,
    united_exclude_lists, view,
};
use crate::sync_path::SyncPath;

/// Raise when the built-in exclusions, the device-bound settings or the blocks that they apply
/// in change, and by the number of removed entries when migrations are removed from the
/// migrator: the schema epoch must never go down.
pub(crate) const SCHEMA_EPOCH_BUMPS: u64 = 0;

const WAYS_OUT_OF_A_CLOUD_COPY: &str = "update this Zed, or change that on the device that set it";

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
    &["agent", "sandbox_permissions"],
    &["agent", "tool_permissions"],
    &["session", "trust_all_worktrees"],
];

/// Settings that hold credentials or grants for the object that they are in.
/// Such an object stays on the device as a whole where it holds one of them: a synced command
/// or URL must never receive the credentials of this device.
pub(crate) const DEVICE_BOUND_SETTINGS: &[(&[&str], &[&str])] = &[
    (&["lsp", "*", "binary"], &["env"]),
    (&["dap", "*"], &["env"]),
    (
        &["context_servers", "*"],
        &["env", "headers", "oauth", "settings"],
    ),
    (
        &["agent_servers", "*"],
        &["env", "default_mode", "default_config_options"],
    ),
    (&["language_models", "*"], &["api_key", "custom_headers"]),
    (
        &["language_models", "openai_compatible", "*"],
        &["custom_headers"],
    ),
    (
        &["language_models", "anthropic_compatible", "*"],
        &["custom_headers"],
    ),
];

pub struct DocumentSpec {
    /// Clients with a lower epoch cannot migrate the document: they only take from it.
    pub schema_epoch: u64,
    pub(crate) classifier: DocumentClassifier,
    pub(crate) built_in_exclusions: Exclusions,
    /// Where settings can be: the root, and the blocks that Zed merges into it.
    pub(crate) scopes: Vec<Vec<&'static str>>,
    pub(crate) device_bound: &'static [(&'static [&'static str], &'static [&'static str])],
    pub(crate) migrate: fn(&str) -> Result<Option<String>>,
    /// Some wrong values make Zed drop a whole group of settings, or the whole file.
    pub(crate) settings_error: fn(&str) -> Option<String>,
}

static USER_SETTINGS: OnceLock<DocumentSpec> = OnceLock::new();

impl DocumentSpec {
    pub fn user_settings() -> &'static Self {
        USER_SETTINGS.get_or_init(|| {
            let mut generator = schemars::generate::SchemaSettings::draft2019_09().into_generator();
            let schema = generator
                .root_schema_for::<UserSettingsContent>()
                .to_value();
            DocumentSpec {
                schema_epoch: DocumentSpec::user_settings_schema_epoch(),
                classifier: DocumentClassifier::new(schema),
                built_in_exclusions: built_in_settings_exclusions(),
                scopes: scope_prefixes(),
                device_bound: DEVICE_BOUND_SETTINGS,
                migrate: migrator::migrate_settings,
                settings_error: |text| match UserSettingsContent::parse_json(text) {
                    (Some(_), ParseStatus::Success | ParseStatus::Unchanged) => None,
                    (_, ParseStatus::Failed { error }) => Some(error),
                    (None, _) => Some(String::from("the settings do not parse")),
                },
            }
        })
    }

    /// The schema epoch of [`Self::user_settings`], without building the settings schema.
    pub fn user_settings_schema_epoch() -> u64 {
        migrator::settings_migrations_count() as u64 + SCHEMA_EPOCH_BUMPS
    }

    pub fn exclusions(&self, exclude_list: Option<&Value>) -> Exclusions {
        self.built_in_exclusions.clone().with_list(exclude_list)
    }

    /// Patterns of the objects that hold a setting which binds them to this device, in every
    /// scope: Zed merges the scopes, so a URL synced at the root would meet headers that a
    /// platform block holds.
    fn bound_objects(&self, document: &Value) -> Vec<Vec<String>> {
        let mut below_scope = BTreeSet::new();
        for scope in &self.scopes {
            for (pattern, settings) in self.device_bound {
                let pattern = scope
                    .iter()
                    .chain(pattern.iter())
                    .copied()
                    .collect::<Vec<_>>();
                values_at(document, &pattern, &mut Vec::new(), &mut |path, value| {
                    let is_bound = value.as_object().is_some_and(|object| {
                        settings.iter().any(|setting| {
                            object.get(*setting).is_some_and(|value| !value.is_null())
                        })
                    });
                    if is_bound {
                        below_scope.insert(path[scope.len()..].to_vec());
                    }
                });
            }
        }
        self.scopes
            .iter()
            .flat_map(|scope| {
                below_scope.iter().map(move |path| {
                    scope
                        .iter()
                        .map(|key| key.to_string())
                        .chain(path.iter().cloned())
                        .collect()
                })
            })
            .collect()
    }

    pub(crate) fn device_exclusions(
        &self,
        exclusions: &Exclusions,
        document: &Value,
    ) -> Exclusions {
        exclusions
            .clone()
            .with_patterns(self.bound_objects(document))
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
    /// The base of the next merge: what the cloud holds after this sync. For an observer, the
    /// base before with what the settings file took from the cloud copy.
    pub merged: Value,
    /// What the cloud holds after this sync: the merged settings, with what the cloud copy holds
    /// where this device excludes something.
    pub uploaded: Value,
    pub exclusions: Vec<String>,
    pub upload: bool,
    /// The cloud copy is of a newer schema epoch: the settings file took what this Zed knows
    /// of it, and nothing is uploaded.
    pub is_observer: bool,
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
    /// What stops the sync, or the action, is not in the settings file.
    #[error("{0}")]
    InvalidCloudCopy(String),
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
    // A newer Zed's document cannot be migrated back. A device that synced takes from it what
    // this Zed knows and uploads nothing; a device that did not cannot start this way.
    let is_observer = remote.is_some_and(|remote| remote.schema_epoch > spec.schema_epoch);
    if is_observer && base.is_none() {
        return Err(PlanError::UpdateRequired);
    }
    let (base_doc, remote_doc) = at_current_epochs(spec, base, remote, is_observer)?;
    check_cloud_exclusions(spec, remote_doc.as_ref())?;

    let exclude_list = merged_exclude_list(base_doc.as_ref(), &local, remote_doc.as_ref());
    let exclusions = spec.exclusions(exclude_list.as_ref());
    let device_exclusions = spec.device_exclusions(&exclusions, &local);
    let root = Node::root(&spec.classifier, &device_exclusions);
    let local_view = view(&root, &local);
    let remote_view = remote_doc.as_ref().map(|remote| view(&root, remote));
    let base_view = base_doc.as_ref().map(|base| view(&root, base));

    let (merged, mut conflicts) = match (&base_view, &remote_view) {
        (Some(base_view), _) => merge(&root, Some(base_view), &local_view, remote_view.as_ref()),
        (None, None) => (local_view.clone(), Vec::new()),
        (None, Some(remote_view)) if *remote_view == local_view => (local_view.clone(), Vec::new()),
        (None, Some(remote_view)) => {
            let remote_doc = remote_doc.as_ref().unwrap_or(remote_view);
            let preview = FirstSyncPreview::new(
                spec,
                &root,
                &exclusions,
                group_id,
                &local,
                &local_view,
                remote_doc,
                remote_view,
            );
            match approved {
                Some((approved, choice)) if **approved == preview => {
                    first_sync(&root, *choice, &local_view, remote_view)
                }
                _ => return Ok(Plan::Choose(Arc::new(preview))),
            }
        }
    };
    let (merged, observed_base) = match &base_view {
        Some(base_view) if is_observer => {
            let (observed, observed_base) = observed(&root, base_view, &local_view, &merged);
            (observed, Some(observed_base))
        }
        _ => (merged, None),
    };

    let (target_doc, settled) = settle(&root, &local, &merged);
    // The settings file cannot take a value of another kind where it keeps an excluded value.
    if let Some(change) = diff(&root, &settled, &merged).first() {
        return Err(PlanError::Invalid(format!(
            "this settings file cannot take {} of the synced settings: it keeps an excluded \
             setting in a value of another kind there; change that value or its exclusion here, \
             or the value on the device that set it",
            Value::String(change.path.to_string())
        )));
    }
    if is_observer {
        conflicts.retain(|conflict| {
            get_in(&merged, conflict.path.segments()) == conflict.remote.as_ref()
        });
    }
    let new_local_text = if target_doc == local {
        None
    } else {
        Some(edited_text(
            spec,
            local_text,
            &local,
            &target_doc,
            |error| {
                PlanError::InvalidCloudCopy(format!(
                    "the synced settings of this group hold a value that this Zed reports an \
                     error for ({error}); {WAYS_OUT_OF_A_CLOUD_COPY}"
                ))
            },
        )?)
    };
    let uploaded = as_stored(spec, &exclusions, &local, &merged, remote_doc.as_ref());
    let agreed_base = base_view
        .as_ref()
        .filter(|_| !is_observer)
        .map(|base_view| {
            let agreed = agreed(&root, base_view, &local_view, &merged);
            as_stored(spec, &exclusions, &local, &agreed, remote_doc.as_ref())
        });
    let merged = match observed_base {
        Some(observed_base) => {
            as_stored(spec, &exclusions, &local, &observed_base, base_doc.as_ref())
        }
        None => uploaded.clone(),
    };
    Ok(Plan::Sync(SyncPlan {
        upload: !is_observer
            && remote.is_none_or(|remote| {
                remote.doc != uploaded || remote.schema_epoch < spec.schema_epoch
            }),
        is_observer,
        agreed_base,
        merged,
        uploaded,
        exclusions: exclusions.pointers(),
        new_local_text,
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
    let exclusions = spec.exclusions(get_in(&local, &EXCLUDE_LIST_PATH));
    let exclusions = spec.device_exclusions(&exclusions, &local);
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
    Ok(Some(edited_text(
        spec,
        local_text,
        &local,
        &target_doc,
        |error| {
            PlanError::InvalidCloudCopy(format!(
                "the value of this device is one that this Zed cannot load ({error})"
            ))
        },
    )?))
}

/// The settings text that holds the synced settings of a revision. What is excluded now, by
/// the group, by the settings file or by the revision, stays as the settings file has it.
pub fn restored_text(
    spec: &DocumentSpec,
    local_text: &str,
    base: Option<&SyncBase>,
    head: Option<&SyncedSettings>,
    schema_epoch: u64,
    revision: &Value,
) -> Result<String, PlanError> {
    let local = parse_local(spec, local_text)?;
    let revision = at_current_epoch(spec, schema_epoch, revision)?;
    if let Some(problem) = invalid_exclusion_of(spec, &revision) {
        return Err(PlanError::Invalid(format!("this revision: {problem}")));
    }
    let (base_doc, head_doc) = at_current_epochs(spec, base, head, false)?;
    check_cloud_exclusions(spec, head_doc.as_ref())?;
    let current_list = merged_exclude_list(base_doc.as_ref(), &local, head_doc.as_ref());
    let exclude_list =
        united_exclude_lists(current_list.as_ref(), get_in(&revision, &EXCLUDE_LIST_PATH));
    let exclusions = spec.exclusions(exclude_list.as_ref());
    let exclusions = spec.device_exclusions(&exclusions, &local);
    let root = Node::root(&spec.classifier, &exclusions);
    let mut desired = view(&root, &revision);
    set_in(&mut desired, &EXCLUDE_LIST_PATH, exclude_list);
    let target_doc = target(&root, &local, &desired);
    edited_text(spec, local_text, &local, &target_doc, |error| {
        PlanError::InvalidCloudCopy(format!(
            "this revision holds a value that this Zed cannot load ({error})"
        ))
    })
}

/// Extends `settings_sync.exclude` of migrated user settings by the paths to which the
/// migration moved excluded values, so that an update of Zed does not start to upload them.
/// An exclusion follows the values that it covers in this file, not the name of a setting:
/// which names a migration replaces is known to its code only.
/// Fails when the exclusions cannot follow, and the migrated text must not be written then.
pub fn keep_exclusions_through_migration(
    original_text: &str,
    migrated_text: String,
) -> Result<String> {
    let extended_text = with_moved_exclusions(original_text, &migrated_text).map_err(|error| {
        anyhow!("settings sync: the exclusions cannot follow the migration: {error:#}")
    })?;
    Ok(extended_text.unwrap_or(migrated_text))
}

fn with_moved_exclusions(original_text: &str, migrated_text: &str) -> Result<Option<String>> {
    let exclude_path = EXCLUDE_LIST_PATH;
    let (Ok(original), Ok(migrated)) =
        (parse_document(original_text), parse_document(migrated_text))
    else {
        return Ok(None);
    };
    if let Some(problem) = invalid_exclusion(&original) {
        anyhow::bail!(problem);
    }
    let Some(exclude_list) = get_in(&original, &exclude_path)
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
    else {
        return Ok(None);
    };
    let spec = DocumentSpec::user_settings();
    if let Some(problem) = invalid_exclusion_of(spec, &original) {
        anyhow::bail!(problem);
    }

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
    .collect::<Vec<_>>();
    if moved.is_empty() {
        return Ok(None);
    }

    let mut extended = migrated.clone();
    let list = exclude_list.iter().cloned().chain(moved).collect();
    set_in(&mut extended, &exclude_path, Some(Value::Array(list)));
    apply_to_text(migrated_text, &migrated, &extended).map(Some)
}

impl FirstSyncPreview {
    #[allow(clippy::too_many_arguments)]
    fn new(
        spec: &DocumentSpec,
        root: &Node,
        exclusions: &Exclusions,
        group_id: &str,
        local_document: &Value,
        local: &Value,
        remote_document: &Value,
        remote: &Value,
    ) -> Self {
        // The cloud's side is told against what it holds: values that an exclusion of the
        // settings file takes off it are removals, though no view shows them.
        let nothing_excluded = Exclusions::default();
        let whole = Node::root(&spec.classifier, &nothing_excluded);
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
                    let uploaded = as_stored(
                        spec,
                        exclusions,
                        local_document,
                        &merged,
                        Some(remote_document),
                    );
                    FirstSyncOption {
                        choice,
                        local_changes: diff(root, local, &merged),
                        cloud_changes: diff(&whole, remote_document, &uploaded),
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
    let local =
        parse_document(local_text).map_err(|error| PlanError::Unreadable(format!("{error:#}")))?;
    let is_switched_on =
        get_in(&local, &[SETTINGS_SYNC_KEY, ENABLED_KEY]) == Some(&Value::Bool(true));
    // Zed reads a file with a wrong exclude list, and with it the switch: off needs no fix.
    match is_switched_on
        .then(|| invalid_exclusion_of(DocumentSpec::user_settings(), &local))
        .flatten()
    {
        Some(problem) => Err(PlanError::Invalid(problem)),
        None => Ok(is_switched_on),
    }
}

fn edited_text(
    spec: &DocumentSpec,
    local_text: &str,
    local: &Value,
    target_doc: &Value,
    unloadable: impl FnOnce(String) -> PlanError,
) -> Result<String, PlanError> {
    let edited = apply_to_text(local_text, local, target_doc).map_err(|error| {
        PlanError::Invalid(format!(
            "the settings file cannot take the synced settings: {error:#}"
        ))
    })?;
    match (spec.settings_error)(&edited) {
        Some(error) => Err(unloadable(error)),
        None => Ok(edited),
    }
}

fn settle(root: &Node, local: &Value, merged: &Value) -> (Value, Value) {
    let target_doc = target(root, local, merged);
    let settled = view(root, &target_doc);
    (target_doc, settled)
}

/// What the cloud holds after an upload of `merged`: the cloud strips what the exclusions name,
/// and keeps the values of `source` at the objects that `local` binds to this device, which this
/// device neither uploads nor takes away from the other devices.
fn as_stored(
    spec: &DocumentSpec,
    exclusions: &Exclusions,
    local: &Value,
    merged: &Value,
    source: Option<&Value>,
) -> Value {
    fn carry(node: &Node, value: &Value, path: &mut Vec<String>, result: &mut Value) {
        if node.excludes(value) {
            set_in(result, path, Some(value.clone()));
        } else if let (true, Value::Object(object)) = (node.has_exclusions_below(), value) {
            for (key, child) in object {
                path.push(key.clone());
                carry(&node.child(key), child, path, result);
                path.pop();
            }
        }
    }
    let pointers = exclusions.pointers();
    let mut stored = merged.clone();
    if let Some(source) = source {
        let mut source = source.clone();
        strip_as_the_cloud_does(&mut source, &pointers);
        let bound = spec.device_exclusions(&Exclusions::default(), local);
        let bound_root = Node::root(&spec.classifier, &bound);
        carry(&bound_root, &source, &mut Vec::new(), &mut stored);
    }
    strip_as_the_cloud_does(&mut stored, &pointers);
    stored
}

/// What a Zed below the group's schema epoch takes of `merged`: the settings that its schema
/// knows, and no removal, which may be a newer Zed's rename or exclusion. Also the base that
/// knows what was taken: a value that newer devices remove later is their removal then, not an
/// addition of this device.
fn observed(root: &Node, base: &Value, local: &Value, merged: &Value) -> (Value, Value) {
    let (mut observed, mut observed_base) = (local.clone(), base.clone());
    for change in diff(root, local, merged) {
        let is_known = change
            .path
            .segments()
            .split_first()
            .is_some_and(|(first, rest)| {
                rest.iter()
                    .fold(root.child(first), |node, key| node.child(key))
                    .is_known()
            });
        if change.after.is_some() && is_known {
            set_in(&mut observed, change.path.segments(), change.after.clone());
            set_in(&mut observed_base, change.path.segments(), change.after);
        }
    }
    (observed, observed_base)
}

fn parse_local(spec: &DocumentSpec, local_text: &str) -> Result<Value, PlanError> {
    let local = parse_valid(spec, local_text)?;
    if (spec.migrate)(local_text)?.is_some() {
        return Err(PlanError::MigrationRequired);
    }
    if let Some(error) = (spec.settings_error)(local_text) {
        return Err(PlanError::Unreadable(error));
    }
    Ok(local)
}

/// An exclusion that this Zed cannot apply may come from a newer one: what it keeps off the
/// cloud and on the device is unknown here, so the cycle stops and a restore is refused.
fn check_cloud_exclusions(
    spec: &DocumentSpec,
    cloud_copy: Option<&Value>,
) -> Result<(), PlanError> {
    match cloud_copy.and_then(|cloud_copy| invalid_exclusion_of(spec, cloud_copy)) {
        Some(problem) => Err(PlanError::InvalidCloudCopy(format!(
            "the synced settings of this group: {problem}; {WAYS_OUT_OF_A_CLOUD_COPY}"
        ))),
        None => Ok(()),
    }
}

fn parse_valid(spec: &DocumentSpec, local_text: &str) -> Result<Value, PlanError> {
    let local =
        parse_document(local_text).map_err(|error| PlanError::Unreadable(format!("{error:#}")))?;
    match invalid_exclusion_of(spec, &local) {
        Some(problem) => Err(PlanError::Invalid(problem)),
        None => Ok(local),
    }
}

/// What is wrong with the exclude list of `document`, if anything. Where this Zed knows the
/// settings, a pointer reaches only into groups of settings and maps, which Zed merges key by
/// key as the cloud strips them: the rest of a value that Zed reads whole may be no value.
fn invalid_exclusion_of(spec: &DocumentSpec, document: &Value) -> Option<String> {
    if let Some(problem) = invalid_exclusion(document) {
        return Some(problem);
    }
    let entries = get_in(document, &EXCLUDE_LIST_PATH)?.as_array()?;
    entries
        .iter()
        .filter_map(Value::as_str)
        .find_map(|pointer| {
            let problem = pointer_problem(spec, pointer)?;
            Some(format!(
                "{SETTINGS_SYNC_KEY}.{EXCLUDE_KEY} holds {}, {problem}",
                Value::String(pointer.to_owned())
            ))
        })
}

fn pointer_problem(spec: &DocumentSpec, pointer: &str) -> Option<String> {
    let path = SyncPath::parse(pointer)?;
    let nothing_excluded = Exclusions::default();
    let mut node = Node::root(&spec.classifier, &nothing_excluded);
    for (depth, key) in path.segments().iter().enumerate() {
        if !node.is_known() {
            return None;
        }
        if !node.is_container() {
            let value = SyncPath::from_segments(&path.segments()[..depth]).to_string();
            let value = Value::String(value);
            return Some(format!(
                "which reaches into {value}, a value that Zed syncs whole; name {value} itself"
            ));
        }
        if key == "*" && node.names_settings() {
            return Some(String::from(
                "whose `*` stands for any setting; a `*` can stand only for the entries of a map, \
                 such as languages or profiles",
            ));
        }
        node = node.child(key);
    }
    None
}

/// The base and the cloud copy at this Zed's schema epoch; an observer takes the cloud copy as
/// it is. Without a cloud copy there is nothing the base could tell apart from a local edit.
fn at_current_epochs(
    spec: &DocumentSpec,
    base: Option<&SyncBase>,
    remote: Option<&SyncedSettings>,
    is_observer: bool,
) -> Result<(Option<Value>, Option<Value>), PlanError> {
    let remote_doc = remote
        .map(|remote| match is_observer {
            true => Ok(remote.doc.clone()),
            false => at_current_epoch(spec, remote.schema_epoch, &remote.doc),
        })
        .transpose()?;
    let base_doc = base
        .filter(|_| remote.is_some())
        .map(|base| at_current_epoch(spec, base.schema_epoch, &base.doc))
        .transpose()?;
    Ok((base_doc, remote_doc))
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
        // Read as Zed reads its settings: a migration can leave the new name of a setting twice.
        Some(migrated) => parse_json_with_comments::<Value>(&migrated)
            .context("parsing a migrated synced document"),
        None => Ok(doc.clone()),
    }
}

fn scope_prefixes() -> Vec<Vec<&'static str>> {
    let override_keys = ReleaseChannelOverrides::OVERRIDE_KEYS
        .iter()
        .chain(PlatformOverrides::OVERRIDE_KEYS);
    override_keys
        .map(|key| Vec::from([*key]))
        .chain([Vec::new(), Vec::from(["profiles", "*", "settings"])])
        .collect()
}

fn built_in_settings_exclusions() -> Exclusions {
    Exclusions::from_patterns(scope_prefixes().into_iter().flat_map(|prefix| {
        BUILT_IN_SETTINGS_EXCLUSIONS
            .iter()
            .map(move |exclusion| prefix.iter().chain(exclusion.iter()).copied().collect())
    }))
}

fn values_at(
    value: &Value,
    pattern: &[&str],
    path: &mut Vec<String>,
    found: &mut impl FnMut(&[String], &Value),
) {
    let Some((first, rest)) = pattern.split_first() else {
        found(path, value);
        return;
    };
    let Some(object) = value.as_object() else {
        return;
    };
    for (key, child) in object {
        if *first == "*" || first == key {
            path.push(key.clone());
            values_at(child, rest, path, found);
            path.pop();
        }
    }
}
