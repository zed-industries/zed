use collections::HashMap;
use std::{hash::Hash, mem};

pub struct IncrementalMap<K, V> {
    values: HashMap<K, V>,
}

#[derive(Clone)]
pub struct MapChanges<K, V>(Vec<Change<K, V>>);

#[derive(Clone)]
pub struct Change<K, V> {
    pub key: K,
    pub old: Option<V>,
    pub new: Option<V>,
}

impl<K: Eq + Hash, V> IncrementalMap<K, V> {
    pub fn new(values: impl IntoIterator<Item = (K, V)>) -> Self {
        Self {
            values: values.into_iter().collect(),
        }
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.values.get(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.values.iter()
    }
}

impl<K: Eq + Hash + Clone, V: PartialEq + Clone> IncrementalMap<K, V> {
    /// Applies updates in order and returns each change, even if a key changes more than once.
    /// `Some(value)` sets the value and `None` removes the key.
    pub fn apply(&mut self, updates: impl IntoIterator<Item = (K, Option<V>)>) -> MapChanges<K, V> {
        let mut changes = Vec::new();
        for (key, new) in updates {
            let old = match &new {
                Some(value) => match self.values.get_mut(&key) {
                    Some(current) if current == value => continue,
                    Some(current) => Some(mem::replace(current, value.clone())),
                    None => self.values.insert(key.clone(), value.clone()),
                },
                None => {
                    let Some(old) = self.values.remove(&key) else {
                        continue;
                    };
                    Some(old)
                }
            };
            changes.push(Change { key, old, new });
        }
        MapChanges(changes)
    }
}

impl<K, V> MapChanges<K, V> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[Change<K, V>] {
        &self.0
    }

    /// Projects the old and new values of each change and keeps only pairs that differ.
    /// A missing value and a projection of `None` both count as absent.
    pub fn filter_map<U: PartialEq>(&self, project: impl Fn(&V) -> Option<U>) -> MapChanges<K, U>
    where
        K: Clone,
    {
        MapChanges(
            self.0
                .iter()
                .filter_map(|change| {
                    let (old, new) = change.project(&project)?;
                    Some(Change {
                        key: change.key.clone(),
                        old,
                        new,
                    })
                })
                .collect(),
        )
    }

    /// Returns whether any change has different old and new selections.
    /// A missing value counts as `None`.
    pub fn any_changed<U: PartialEq>(&self, select: impl Fn(&V) -> Option<U>) -> bool {
        self.0
            .iter()
            .any(|change| change.project(&select).is_some())
    }
}

impl<K, V> Change<K, V> {
    fn project<U: PartialEq>(
        &self,
        project: impl Fn(&V) -> Option<U>,
    ) -> Option<(Option<U>, Option<U>)> {
        let old = self.old.as_ref().and_then(&project);
        let new = self.new.as_ref().and_then(project);
        (old != new).then_some((old, new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_reports_successive_changes_to_the_same_key_in_order() {
        let mut counts = IncrementalMap::new([("a", 1)]);
        let updates = [Some(2), Some(2), None, None, Some(3)];
        let batch = counts.apply(updates.map(|value| ("a", value)));
        let changes = batch
            .as_slice()
            .iter()
            .map(|change| (change.old, change.new));
        assert_eq!(
            changes.collect::<Vec<_>>(),
            [(Some(1), Some(2)), (Some(2), None), (None, Some(3))]
        );
    }

    #[test]
    fn test_filter_map_omits_unchanged_projections() {
        let mut counts = IncrementalMap::new([("a", 2), ("b", 1), ("c", 1)]);
        let changes = counts.apply([("a", Some(1)), ("b", Some(0)), ("c", None), ("d", Some(1))]);
        let positive = changes.filter_map(|&count| (count > 0).then_some(()));
        let changes = positive.as_slice().iter().map(|c| (c.key, c.old, c.new));
        assert_eq!(
            changes.collect::<Vec<_>>(),
            [
                ("b", Some(()), None),
                ("c", Some(()), None),
                ("d", None, Some(())),
            ]
        );
    }
}
