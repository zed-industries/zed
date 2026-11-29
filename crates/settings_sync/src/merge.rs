use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{Context as _, Result, ensure};
use cloud_api_client::SyncedSettingsPathProvenance;
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use settings_json::{infer_json_indent_size, parse_json_with_comments, update_value_in_json_text};

use crate::classifier::DocumentClassifier;
use crate::sync_path::SyncPath;

pub(crate) const SETTINGS_SYNC_KEY: &str = "settings_sync";
pub(crate) const ENABLED_KEY: &str = "enabled";
pub(crate) const EXCLUDE_KEY: &str = "exclude";

const EXCLUDE_LIST_PATH: [&str; 2] = [SETTINGS_SYNC_KEY, EXCLUDE_KEY];
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_992.0;

/// A pattern is a JSON pointer whose `*` segments match any one key.
/// It covers the node it names and everything below it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exclusions {
    patterns: BTreeSet<Vec<Segment>>,
}

impl Exclusions {
    pub fn from_patterns<'a>(patterns: impl IntoIterator<Item = Vec<&'a str>>) -> Self {
        Self {
            patterns: patterns
                .into_iter()
                .map(|pattern| pattern.into_iter().map(Segment::new).collect())
                .collect(),
        }
    }

    pub fn with_list(mut self, list: Option<&Value>) -> Self {
        let pointers = list.and_then(Value::as_array).into_iter().flatten();
        self.patterns
            .extend(pointers.filter_map(Value::as_str).filter_map(parse_pattern));
        self
    }

    pub fn pointers(&self) -> Vec<String> {
        self.patterns
            .iter()
            .map(|pattern| {
                SyncPath::from_segments(pattern.iter().map(|segment| match segment {
                    Segment::Any => "*",
                    Segment::Key(key) => key.as_str(),
                }))
                .to_string()
            })
            .collect()
    }
}

#[derive(Clone)]
pub struct Node<'a> {
    classifier: &'a DocumentClassifier,
    schema: Option<&'a Value>,
    patterns: Vec<&'a [Segment]>,
    /// How many keys of the exclude list's path lead here, while they all do.
    exclude_list_depth: Option<usize>,
}

impl<'a> Node<'a> {
    pub fn root(classifier: &'a DocumentClassifier, exclusions: &'a Exclusions) -> Self {
        Self {
            classifier,
            schema: Some(classifier.root_schema()),
            patterns: exclusions.patterns.iter().map(Vec::as_slice).collect(),
            exclude_list_depth: Some(0),
        }
    }

    fn child(&self, key: &str) -> Self {
        Self {
            classifier: self.classifier,
            schema: self
                .schema
                .and_then(|schema| self.classifier.container_view(schema))
                .and_then(|view| view.child_schema(key)),
            patterns: self
                .patterns
                .iter()
                .filter_map(|pattern| {
                    let (first, rest) = pattern.split_first()?;
                    first.matches(key).then_some(rest)
                })
                .collect(),
            exclude_list_depth: self
                .exclude_list_depth
                .filter(|depth| EXCLUDE_LIST_PATH.get(*depth) == Some(&key))
                .map(|depth| depth + 1),
        }
    }

    fn is_exclude_list(&self) -> bool {
        self.exclude_list_depth == Some(EXCLUDE_LIST_PATH.len())
    }

    fn is_excluded(&self) -> bool {
        self.patterns.iter().any(|pattern| pattern.is_empty())
    }

    fn has_exclusions_below(&self) -> bool {
        self.patterns.iter().any(|pattern| !pattern.is_empty())
    }

    /// Whether an object here is merged key by key.
    /// An exclusion below splits an otherwise atomic object, so that its other keys still sync.
    fn is_container(&self) -> bool {
        self.has_exclusions_below()
            || self
                .schema
                .is_some_and(|schema| self.classifier.container_view(schema).is_some())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conflict {
    pub path: SyncPath,
    pub local: Option<Value>,
    pub remote: Option<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub path: SyncPath,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// Parses a JSONC document into an object, refusing duplicate keys: which of two values a
/// reader takes is not something an edit of the text can respect.
pub fn parse_document(text: &str) -> Result<Value> {
    if text.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let StrictValue(document) = parse_json_with_comments(text)?;
    ensure!(document.is_object(), "the document is not a JSON object");
    Ok(document)
}

pub fn invalid_exclusion(document: &Value) -> Option<String> {
    let settings_sync = document
        .get(SETTINGS_SYNC_KEY)
        .filter(|value| !value.is_null())?;
    let Some(settings_sync) = settings_sync.as_object() else {
        return Some(format!("{SETTINGS_SYNC_KEY} must be an object"));
    };
    let list = settings_sync
        .get(EXCLUDE_KEY)
        .filter(|value| !value.is_null())?;
    let Some(entries) = list.as_array() else {
        return Some(format!("{SETTINGS_SYNC_KEY}.{EXCLUDE_KEY} must be a list"));
    };
    entries
        .iter()
        .find(|entry| entry.as_str().and_then(parse_pattern).is_none())
        .map(|entry| {
            format!(
                "{SETTINGS_SYNC_KEY}.{EXCLUDE_KEY} holds {entry}, which is not a JSON pointer \
                 such as \"/proxy\", or covers the exclude list itself"
            )
        })
}

pub fn merged_exclude_list(
    base: Option<&Value>,
    local: &Value,
    remote: Option<&Value>,
) -> Option<Value> {
    let list = |document: &'_ Value| get_in(document, &EXCLUDE_LIST_PATH).cloned();
    merge_exclude_lists(
        base.and_then(list).as_ref(),
        list(local).as_ref(),
        remote.and_then(list).as_ref(),
    )
}

/// What sync sees of a document: no excluded values, no `null` members, no empty containers,
/// numbers in a form that survives a JSON round trip, and the exclude list as a sorted set.
pub fn view(root: &Node, document: &Value) -> Value {
    view_node(root, document).unwrap_or_else(empty_object)
}

pub fn merge(
    root: &Node,
    base: Option<&Value>,
    local: &Value,
    remote: Option<&Value>,
) -> (Value, Vec<Conflict>) {
    let mut conflicts = Vec::new();
    let merged = merge_node(
        root,
        &mut Vec::new(),
        base,
        Some(local),
        remote,
        &mut conflicts,
    );
    (merged.unwrap_or_else(empty_object), conflicts)
}

/// One side replaces the other; the exclude lists are still united, so that no side loses an
/// exclusion it relies on.
pub fn replace(winner: &Value, loser: &Value) -> Value {
    let mut replaced = winner.clone();
    let list = |view: &'_ Value| get_in(view, &EXCLUDE_LIST_PATH).cloned();
    set_in(
        &mut replaced,
        &EXCLUDE_LIST_PATH,
        merge_exclude_lists(None, list(winner).as_ref(), list(loser).as_ref()),
    );
    replaced
}

pub fn diff(root: &Node, before: &Value, after: &Value) -> Vec<Change> {
    let mut changes = Vec::new();
    diff_node(
        root,
        &mut Vec::new(),
        Some(before),
        Some(after),
        &mut changes,
    );
    changes
}

/// The document that keeps everything of `document` that sync does not see (excluded values,
/// unchanged literals, `null` members, empty objects) and whose view otherwise is `desired`.
///
/// Where `desired` holds a value that is no object and `document` holds excluded values,
/// the value does not fit without deleting them: `document` keeps what it has there.
pub fn target(root: &Node, document: &Value, desired: &Value) -> Value {
    target_node(root, Some(document), Some(desired)).unwrap_or_else(empty_object)
}

/// The base of the next merge once the cloud holds `merged`, which this device uploaded from
/// the view `local`. Where the two agree, both sides hold this device's value. Elsewhere the
/// cloud's value has not reached the settings file yet, and only `base` can tell later whose
/// edit a difference is.
pub fn agreed(root: &Node, base: &Value, local: &Value, merged: &Value) -> Value {
    agreed_node(root, Some(base), Some(local), Some(merged)).unwrap_or_else(empty_object)
}

/// Edits `text`, which parses to `document`, so that it parses to `target`.
/// Only changed keys are touched; comments and formatting elsewhere survive.
/// The edit is read back: the editing function does not handle every key and value.
pub fn apply_to_text(text: &str, document: &Value, target: &Value) -> Result<String> {
    let mut new_text = text.to_owned();
    update_value_in_json_text(
        &mut new_text,
        &mut Vec::new(),
        infer_json_indent_size(text),
        document,
        target,
        &mut Vec::new(),
    );
    let edited = parse_document(&new_text).context("the edited settings do not parse")?;
    // A number does not always read back as it was written.
    ensure!(
        with_canonical_numbers(&edited, true) == with_canonical_numbers(target, true),
        "the edited settings do not hold the expected values"
    );
    Ok(new_text)
}

pub fn with_value_at(text: &str, path: &[&str], value: Value) -> Result<String> {
    let document = parse_document(text)?;
    let mut target = document.clone();
    set_in(&mut target, path, Some(value));
    apply_to_text(text, &document, &target)
}

pub fn get_in<'a, K: AsRef<str>>(document: &'a Value, path: &[K]) -> Option<&'a Value> {
    path.iter()
        .try_fold(document, |value, key| value.as_object()?.get(key.as_ref()))
}

pub fn set_in<K: AsRef<str>>(view: &mut Value, path: &[K], value: Option<Value>) {
    let (Value::Object(object), Some((key, rest))) = (view, path.split_first()) else {
        return;
    };
    let key = key.as_ref();
    if rest.is_empty() {
        match value {
            Some(value) => {
                object.insert(key.to_owned(), value);
            }
            None => {
                object.remove(key);
            }
        }
        return;
    }
    let child = object.entry(key).or_insert_with(empty_object);
    if !child.is_object() {
        *child = empty_object();
    }
    set_in(child, rest, value);
    if child.as_object().is_some_and(Map::is_empty) {
        object.remove(key);
    }
}

pub fn changed_by<'a>(
    provenance: &'a BTreeMap<String, SyncedSettingsPathProvenance>,
    path: &SyncPath,
) -> Option<&'a str> {
    let pointer = path.to_string();
    let below = format!("{pointer}/");
    provenance
        .iter()
        .filter(|(changed, _)| **changed == pointer || changed.starts_with(&below))
        .max_by_key(|(_, entry)| entry.version)
        .map(|(_, entry)| entry.system_id.as_str())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Segment {
    Any,
    Key(String),
}

impl Segment {
    fn new(segment: &str) -> Self {
        match segment {
            "*" => Self::Any,
            key => Self::Key(key.to_owned()),
        }
    }

    fn matches(&self, key: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Key(expected) => expected == key,
        }
    }
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Self)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(StrictValue(item)) = sequence.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let StrictValue(value) = map.next_value()?;
            if object.contains_key(&key) {
                return Err(A::Error::custom(format!("duplicate key {key:?}")));
            }
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}

/// Refuses two kinds of pointers that are valid JSON pointers:
/// one that ends in `/` names a key that is the empty text, which is a typo of the pointer
/// before the `/` far more often than it is meant;
/// one that covers the exclude list, or reaches into it, would keep the list itself off the
/// cloud, and the other devices would take that for the end of every exclusion.
fn parse_pattern(pointer: &str) -> Option<Vec<Segment>> {
    let path = SyncPath::parse(pointer)?;
    if path.segments().last().is_some_and(String::is_empty) {
        return None;
    }
    let pattern = path
        .segments()
        .iter()
        .map(|key| Segment::new(key))
        .collect::<Vec<_>>();
    let reaches_exclude_list = pattern
        .iter()
        .zip(EXCLUDE_LIST_PATH)
        .all(|(segment, key)| segment.matches(key));
    (!reaches_exclude_list).then_some(pattern)
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

fn exclude_set<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
    let mut entries = entries.into_iter().cloned().collect::<Vec<_>>();
    entries.sort_by_cached_key(Value::to_string);
    entries.dedup();
    entries
}

fn view_node(node: &Node, value: &Value) -> Option<Value> {
    if node.is_excluded() {
        return None;
    }
    match value {
        Value::Null => None,
        Value::Object(object) if node.is_container() => {
            let children = object
                .iter()
                .filter_map(|(key, child)| Some((key.clone(), view_node(&node.child(key), child)?)))
                .collect::<Map<_, _>>();
            (!children.is_empty()).then_some(Value::Object(children))
        }
        // A pointer into a list cannot name a stable element, so it keeps the whole list local.
        Value::Array(_) if node.has_exclusions_below() => None,
        Value::Array(entries) if node.is_exclude_list() => {
            let entries = exclude_set(entries);
            (!entries.is_empty()).then_some(Value::Array(entries))
        }
        leaf => Some(canonical(leaf)),
    }
}

/// The form in which a value is compared and uploaded: numbers that survive a JSON round
/// trip, and no `null` members.
pub fn canonical(value: &Value) -> Value {
    with_canonical_numbers(value, false)
}

fn with_canonical_numbers(value: &Value, keeps_nulls: bool) -> Value {
    match value {
        Value::Number(number) => Value::Number(canonical_number(number)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| with_canonical_numbers(item, keeps_nulls))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(_, member)| keeps_nulls || !member.is_null())
                .map(|(key, member)| (key.clone(), with_canonical_numbers(member, keeps_nulls)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// serde_json does not read every float back as it wrote it, which would make an unchanged
/// number look edited. Numbers with at most 15 significant digits do survive, so floats are
/// rounded to that; whole ones become integers, so that `15.0` and `15` are one value.
fn canonical_number(number: &Number) -> Number {
    let Some(float) = number.as_f64().filter(|_| number.is_f64()) else {
        return number.clone();
    };
    let rounded = format!("{float:.14e}").parse::<f64>().unwrap_or(float);
    if rounded.fract() == 0.0 && rounded.abs() <= MAX_SAFE_INTEGER {
        Number::from(rounded as i64)
    } else {
        Number::from_f64(rounded).unwrap_or_else(|| number.clone())
    }
}

fn merge_node(
    node: &Node,
    path: &mut Vec<String>,
    base: Option<&Value>,
    local: Option<&Value>,
    remote: Option<&Value>,
    conflicts: &mut Vec<Conflict>,
) -> Option<Value> {
    if local == remote {
        return local.cloned();
    }
    if node.is_exclude_list() {
        return merge_exclude_lists(base, local, remote);
    }
    if let Some((local_object, remote_object)) = container_sides(node, local, remote) {
        let base_object = base.and_then(Value::as_object);
        let mut merged = Map::new();
        for key in union_keys(local_object, remote_object) {
            path.push(key.clone());
            let child = merge_node(
                &node.child(key),
                path,
                base_object.and_then(|object| object.get(key)),
                local_object.and_then(|object| object.get(key)),
                remote_object.and_then(|object| object.get(key)),
                conflicts,
            );
            path.pop();
            if let Some(child) = child {
                merged.insert(key.clone(), child);
            }
        }
        return (!merged.is_empty()).then_some(Value::Object(merged));
    }
    if local == base {
        return remote.cloned();
    }
    if remote != base {
        conflicts.push(Conflict {
            path: SyncPath::from_segments(path.iter().map(String::as_str)),
            local: local.cloned(),
            remote: remote.cloned(),
        });
        return remote.cloned();
    }
    local.cloned()
}

/// An exclusion that only one side adds must not be lost to the other side's edit of the list,
/// so the list merges as a set: additions of both sides stay, a removal by either side wins.
fn merge_exclude_lists<'a>(
    base: Option<&'a Value>,
    local: Option<&'a Value>,
    remote: Option<&'a Value>,
) -> Option<Value> {
    let entries = |list: Option<&'a Value>| {
        list.and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let (base_entries, local_entries, remote_entries) =
        (entries(base), entries(local), entries(remote));
    let merged = exclude_set(local_entries.iter().chain(remote_entries).filter(|entry| {
        !base_entries.contains(entry)
            || (local_entries.contains(entry) && remote_entries.contains(entry))
    }));
    (!merged.is_empty()).then_some(Value::Array(merged))
}

fn agreed_node(
    node: &Node,
    base: Option<&Value>,
    local: Option<&Value>,
    merged: Option<&Value>,
) -> Option<Value> {
    if local == merged {
        return merged.cloned();
    }
    let Some((local_object, merged_object)) = container_sides(node, local, merged) else {
        return base.cloned();
    };
    let base_object = base.and_then(Value::as_object);
    let mut agreed = Map::new();
    for key in union_keys(local_object, merged_object) {
        let child = agreed_node(
            &node.child(key),
            base_object.and_then(|object| object.get(key)),
            local_object.and_then(|object| object.get(key)),
            merged_object.and_then(|object| object.get(key)),
        );
        if let Some(child) = child {
            agreed.insert(key.clone(), child);
        }
    }
    (!agreed.is_empty()).then_some(Value::Object(agreed))
}

fn diff_node(
    node: &Node,
    path: &mut Vec<String>,
    before: Option<&Value>,
    after: Option<&Value>,
    changes: &mut Vec<Change>,
) {
    if before == after {
        return;
    }
    let Some((before_object, after_object)) = container_sides(node, before, after) else {
        changes.push(Change {
            path: SyncPath::from_segments(path.iter().map(String::as_str)),
            before: before.cloned(),
            after: after.cloned(),
        });
        return;
    };
    for key in union_keys(before_object, after_object) {
        path.push(key.clone());
        diff_node(
            &node.child(key),
            path,
            before_object.and_then(|object| object.get(key)),
            after_object.and_then(|object| object.get(key)),
            changes,
        );
        path.pop();
    }
}

fn container_sides<'a>(
    node: &Node,
    left: Option<&'a Value>,
    right: Option<&'a Value>,
) -> Option<(
    Option<&'a Map<String, Value>>,
    Option<&'a Map<String, Value>>,
)> {
    let as_object = |side: Option<&'a Value>| match side {
        None => Some(None),
        Some(Value::Object(object)) => Some(Some(object)),
        Some(_) => None,
    };
    if !node.is_container() {
        return None;
    }
    Some((as_object(left)?, as_object(right)?))
}

fn union_keys<'a>(
    first: Option<&'a Map<String, Value>>,
    second: Option<&'a Map<String, Value>>,
) -> impl Iterator<Item = &'a String> {
    let first_keys = first.into_iter().flat_map(Map::keys);
    let second_keys = second
        .into_iter()
        .flat_map(Map::keys)
        .filter(move |key| first.is_none_or(|first| !first.contains_key(*key)));
    first_keys.chain(second_keys)
}

fn target_node(node: &Node, document: Option<&Value>, desired: Option<&Value>) -> Option<Value> {
    if node.is_excluded() {
        return document.cloned();
    }
    if document
        .and_then(|document| view_node(node, document))
        .as_ref()
        == desired
    {
        return document.cloned();
    }
    let Some(document) = document else {
        return desired.cloned();
    };
    match (document, desired) {
        (Value::Object(object), None | Some(Value::Object(_))) if node.is_container() => {
            Some(Value::Object(target_children(
                node,
                object,
                desired.and_then(Value::as_object),
            )))
        }
        (_, Some(_)) if holds_excluded(node, document) => Some(document.clone()),
        (_, Some(desired)) => Some(keeping_null_members(document, desired)),
        (_, None) => None,
    }
}

fn target_children(
    node: &Node,
    object: &Map<String, Value>,
    desired: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut children = Map::new();
    for (key, child) in object {
        let desired_child = desired.and_then(|desired| desired.get(key));
        if let Some(child) = target_node(&node.child(key), Some(child), desired_child) {
            children.insert(key.clone(), child);
        }
    }
    for (key, desired_child) in desired.into_iter().flatten() {
        if !object.contains_key(key) {
            children.insert(key.clone(), desired_child.clone());
        }
    }
    children
}

/// `desired`, with the `null` members that `document` has in the same objects: sync does not
/// see them, so it does not remove them either.
fn keeping_null_members(document: &Value, desired: &Value) -> Value {
    let (Value::Object(document), Value::Object(desired_object)) = (document, desired) else {
        return desired.clone();
    };
    let mut kept = desired_object.clone();
    for (key, member) in document {
        match kept.get_mut(key) {
            Some(desired_member) => *desired_member = keeping_null_members(member, desired_member),
            None if member.is_null() => {
                kept.insert(key.clone(), Value::Null);
            }
            None => {}
        }
    }
    Value::Object(kept)
}

fn holds_excluded(node: &Node, value: &Value) -> bool {
    if value.is_null() {
        return false;
    }
    if node.is_excluded() {
        return true;
    }
    if !node.has_exclusions_below() {
        return false;
    }
    match value {
        Value::Array(_) => true,
        Value::Object(object) => object
            .iter()
            .any(|(key, child)| holds_excluded(&node.child(key), child)),
        _ => false,
    }
}
