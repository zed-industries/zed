mod incremental;

use gpui::{App, Context, Entity, EventEmitter, Subscription};
pub use incremental::{Change, IncrementalMap, MapChanges};

pub trait ContextExt<T: 'static> {
    /// Calls `on_change` once per source event if `select` returns different results
    /// for the old and new values of any change in `changes(event)`.
    ///
    /// A missing value counts as `None`. Both selections use the app state at
    /// event delivery. Changes to other state that `select` reads do not trigger
    /// the subscription.
    fn subscribe_with_selector<Source, E, K, V, S: PartialEq>(
        &mut self,
        source: &Entity<Source>,
        changes: impl Fn(&E) -> &MapChanges<K, V> + 'static,
        select: impl Fn(&V, &App) -> Option<S> + 'static,
        on_change: impl FnMut(&mut T, &mut Context<T>) + 'static,
    ) -> Subscription
    where
        Source: EventEmitter<E> + 'static,
        E: 'static,
        K: 'static,
        V: 'static;
}

impl<T: 'static> ContextExt<T> for Context<'_, T> {
    fn subscribe_with_selector<Source, E, K, V, S: PartialEq>(
        &mut self,
        source: &Entity<Source>,
        changes: impl Fn(&E) -> &MapChanges<K, V> + 'static,
        select: impl Fn(&V, &App) -> Option<S> + 'static,
        mut on_change: impl FnMut(&mut T, &mut Context<T>) + 'static,
    ) -> Subscription
    where
        Source: EventEmitter<E> + 'static,
        E: 'static,
        K: 'static,
        V: 'static,
    {
        self.subscribe(source, move |this, _, event, cx| {
            if changes(event).any_changed(|value| select(value, cx)) {
                on_change(this, cx);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext;

    struct Counts(IncrementalMap<&'static str, usize>);

    impl EventEmitter<MapChanges<&'static str, usize>> for Counts {}

    #[gpui::test]
    fn test_selector_notifies_once_for_a_batch_that_changes_visible_values(
        cx: &mut gpui::TestAppContext,
    ) {
        let counts = cx.new(|_| Counts(IncrementalMap::new([("a", 100)])));
        let notifications = cx.new(|cx| {
            cx.subscribe_with_selector(
                &counts,
                |event| event,
                |&count, _| (count > 0).then_some(count.min(100)),
                |notifications, _| *notifications += 1,
            )
            .detach();
            0
        });

        for (updates, expected) in [
            ([("a", Some(101)), ("b", Some(0))], 0),
            ([("a", None), ("b", Some(1))], 1),
        ] {
            counts.update(cx, |counts, cx| cx.emit(counts.0.apply(updates)));
            assert_eq!(notifications.read_with(cx, |count, _| *count), expected);
        }
    }
}
