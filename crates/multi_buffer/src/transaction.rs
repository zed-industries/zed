use gpui::{App, Context, Entity};
use language::{self, Buffer, BufferEditSource, TransactionId};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    time::{Duration, Instant},
};
use sum_tree::Bias;
use text::BufferId;

use crate::{Anchor, BufferState, MultiBufferOffset};

use super::{Event, MultiBuffer};

#[derive(Clone)]
pub(super) struct History {
    next_transaction_id: TransactionId,
    undo_stack: Vec<Transaction>,
    redo_stack: Vec<Transaction>,
    transaction_depth: usize,
    group_interval: Duration,
    /// When a buffer last finalized its history, as of the start of the last transaction.
    finalized_at: Option<Instant>,
}

impl Default for History {
    fn default() -> Self {
        History {
            next_transaction_id: clock::Lamport::MIN,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            transaction_depth: 0,
            group_interval: Duration::from_millis(300),
            finalized_at: None,
        }
    }
}

#[derive(Clone)]
struct Transaction {
    id: TransactionId,
    buffer_transactions: HashMap<BufferId, text::TransactionId>,
    first_edit_at: Instant,
    last_edit_at: Instant,
    suppress_grouping: bool,
    undone_at: Option<Instant>,
    /// Whether the buffers' transactions were made outside the multibuffer, such as by formatting.
    /// Undoing them then keeps the edits made after them in their buffers.
    is_external: bool,
}

impl History {
    fn start_transaction(&mut self, now: Instant) -> Option<TransactionId> {
        self.transaction_depth += 1;
        if self.transaction_depth == 1 {
            let id = self.next_transaction_id.tick();
            self.undo_stack.push(Transaction {
                id,
                buffer_transactions: Default::default(),
                first_edit_at: now,
                last_edit_at: now,
                suppress_grouping: false,
                undone_at: None,
                is_external: false,
            });
            Some(id)
        } else {
            None
        }
    }

    fn end_transaction(
        &mut self,
        now: Instant,
        buffer_transactions: HashMap<BufferId, text::TransactionId>,
    ) -> bool {
        assert_ne!(self.transaction_depth, 0);
        self.transaction_depth -= 1;
        if self.transaction_depth == 0 {
            if buffer_transactions.is_empty() {
                self.undo_stack.pop();
                false
            } else {
                self.redo_stack.clear();
                let transaction = self.undo_stack.last_mut().unwrap();
                transaction.last_edit_at = now;
                for (buffer_id, transaction_id) in buffer_transactions {
                    transaction
                        .buffer_transactions
                        .entry(buffer_id)
                        .or_insert(transaction_id);
                }
                true
            }
        } else {
            false
        }
    }

    fn push_transaction<'a, T>(
        &mut self,
        buffer_transactions: T,
        now: Instant,
        buffers: &BTreeMap<BufferId, BufferState>,
        cx: &App,
    ) -> Vec<TransactionId>
    where
        T: IntoIterator<Item = (&'a Entity<Buffer>, &'a language::Transaction)>,
    {
        // Entries started since a transaction's first edit, in any buffer, are undone first.
        let mut transactions = BTreeMap::<usize, Transaction>::new();
        let mut edited_at = HashMap::new();
        for (buffer, transaction) in buffer_transactions {
            assert_eq!(self.transaction_depth, 0);
            let buffer = buffer.read(cx);
            let Some(first_edit_at) = buffer.first_edit_at(transaction.id) else {
                continue;
            };
            edited_at.insert(buffer.remote_id(), first_edit_at);
            // A transaction that was undone meanwhile is redone with the entry it was undone with.
            if buffer.is_undone(transaction.id) {
                continue;
            }
            let mut entries = self.undo_stack.iter();
            let ix = entries.position(|entry| entry.first_edit_at >= first_edit_at);
            let entry = transactions
                .entry(ix.unwrap_or(self.undo_stack.len()))
                .or_insert_with(|| Transaction {
                    id: self.next_transaction_id.tick(),
                    buffer_transactions: HashMap::default(),
                    first_edit_at,
                    last_edit_at: now,
                    suppress_grouping: true,
                    undone_at: None,
                    is_external: true,
                });
            entry
                .buffer_transactions
                .insert(buffer.remote_id(), transaction.id);
        }
        let ids = Vec::from_iter(transactions.values().map(|transaction| transaction.id));
        // Inserting the higher entries first keeps the lower positions valid.
        for (ix, transaction) in transactions.into_iter().rev() {
            self.undo_stack.insert(ix, transaction);
        }
        let Some(first_edit_at) = edited_at.values().min() else {
            return ids;
        };
        // The first edit clears the redo stack, as any edit does, so only the entries undone since
        // then stay. Later edits clear the redo stacks of their own buffers, or would if they weren't
        // remote. An entry that was there can't be redone as a whole, and redoing one below it in its
        // other buffers would redo the rest of it.
        let mut stale_buffers = HashSet::new();
        for ix in (0..self.redo_stack.len()).rev() {
            let entry = &self.redo_stack[ix];
            let was_undone_before = |at: &Instant| entry.undone_at <= Some(*at);
            let mut buffer_transactions = entry.buffer_transactions.iter();
            let is_stale = buffer_transactions.any(|(buffer_id, transaction_id)| {
                let buffer = buffers.get(buffer_id).map(|state| state.buffer.read(cx));
                let is_gone = |buffer: &Buffer| buffer.get_transaction(*transaction_id).is_none();
                stale_buffers.contains(buffer_id)
                    || edited_at.get(buffer_id).is_some_and(was_undone_before)
                    || buffer.is_some_and(is_gone)
            });
            if is_stale || was_undone_before(first_edit_at) {
                let entry = self.redo_stack.remove(ix);
                stale_buffers.extend(entry.buffer_transactions.into_keys());
            }
        }
        ids
    }

    fn finalize_last_transaction(&mut self) {
        if let Some(transaction) = self.undo_stack.last_mut() {
            transaction.suppress_grouping = true;
        }
    }

    fn forget(&mut self, transaction_id: TransactionId) -> Option<Transaction> {
        if let Some(ix) = self
            .undo_stack
            .iter()
            .rposition(|transaction| transaction.id == transaction_id)
        {
            Some(self.undo_stack.remove(ix))
        } else if let Some(ix) = self
            .redo_stack
            .iter()
            .rposition(|transaction| transaction.id == transaction_id)
        {
            Some(self.redo_stack.remove(ix))
        } else {
            None
        }
    }

    fn transaction(&self, transaction_id: TransactionId) -> Option<&Transaction> {
        self.undo_stack
            .iter()
            .find(|transaction| transaction.id == transaction_id)
            .or_else(|| {
                self.redo_stack
                    .iter()
                    .find(|transaction| transaction.id == transaction_id)
            })
    }

    fn transaction_mut(&mut self, transaction_id: TransactionId) -> Option<&mut Transaction> {
        self.undo_stack
            .iter_mut()
            .find(|transaction| transaction.id == transaction_id)
            .or_else(|| {
                self.redo_stack
                    .iter_mut()
                    .find(|transaction| transaction.id == transaction_id)
            })
    }

    fn pop_undo(&mut self) -> Option<&mut Transaction> {
        assert_eq!(self.transaction_depth, 0);
        if let Some(mut transaction) = self.undo_stack.pop() {
            transaction.undone_at = Some(Instant::now());
            self.redo_stack.push(transaction);
            self.redo_stack.last_mut()
        } else {
            None
        }
    }

    fn pop_redo(&mut self) -> Option<&mut Transaction> {
        assert_eq!(self.transaction_depth, 0);
        if let Some(transaction) = self.redo_stack.pop() {
            self.undo_stack.push(transaction);
            self.undo_stack.last_mut()
        } else {
            None
        }
    }

    fn remove_from_undo(&mut self, transaction_id: TransactionId) -> Option<&Transaction> {
        let ix = self
            .undo_stack
            .iter()
            .rposition(|transaction| transaction.id == transaction_id)?;
        let mut transaction = self.undo_stack.remove(ix);
        transaction.undone_at = Some(Instant::now());
        self.redo_stack.push(transaction);
        self.redo_stack.last()
    }

    /// Edits before and after a buffer finalized its history, such as when it was formatted, aren't
    /// grouped by their interval, whichever buffers they're in.
    fn may_group_after(&self, transaction: &Transaction) -> bool {
        !transaction.suppress_grouping && self.finalized_at < Some(transaction.last_edit_at)
    }

    fn group(&mut self) -> Option<TransactionId> {
        let mut count = 0;
        let mut transactions = self.undo_stack.iter();
        if let Some(mut transaction) = transactions.next_back() {
            while let Some(prev_transaction) = transactions.next_back() {
                if self.may_group_after(prev_transaction)
                    && transaction.first_edit_at - prev_transaction.last_edit_at
                        <= self.group_interval
                {
                    transaction = prev_transaction;
                    count += 1;
                } else {
                    break;
                }
            }
        }
        self.group_trailing(count)
    }

    fn group_until(&mut self, transaction_id: TransactionId) {
        let mut count = 0;
        for transaction in self.undo_stack.iter().rev() {
            if transaction.id == transaction_id {
                self.group_trailing(count);
                break;
            } else if transaction.suppress_grouping {
                break;
            } else {
                count += 1;
            }
        }
    }

    fn group_trailing(&mut self, n: usize) -> Option<TransactionId> {
        let new_len = self.undo_stack.len() - n;
        let (transactions_to_keep, transactions_to_merge) = self.undo_stack.split_at_mut(new_len);
        if let Some(last_transaction) = transactions_to_keep.last_mut() {
            if let Some(transaction) = transactions_to_merge.last() {
                last_transaction.last_edit_at = transaction.last_edit_at;
            }
            for to_merge in transactions_to_merge {
                for (buffer_id, transaction_id) in &to_merge.buffer_transactions {
                    last_transaction
                        .buffer_transactions
                        .entry(*buffer_id)
                        .or_insert(*transaction_id);
                }
            }
        }

        self.undo_stack.truncate(new_len);
        self.undo_stack.last().map(|t| t.id)
    }

    pub(super) fn transaction_depth(&self) -> usize {
        self.transaction_depth
    }

    pub fn set_group_interval(&mut self, group_interval: Duration) {
        self.group_interval = group_interval;
    }
}

impl MultiBuffer {
    pub fn start_transaction(&mut self, cx: &mut Context<Self>) -> Option<TransactionId> {
        self.start_transaction_at(Instant::now(), cx)
    }

    pub fn start_transaction_at(
        &mut self,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<TransactionId> {
        if let Some(buffer) = self.as_singleton() {
            return buffer.update(cx, |buffer, _| buffer.start_transaction_at(now));
        }

        if self.history.transaction_depth == 0 {
            self.history.finalized_at = self
                .buffers
                .values()
                .filter_map(|state| state.buffer.read(cx).last_finalized_at())
                .max();
            // Undoing the new transaction would also undo what its buffers group it with.
            let last_transaction = self.history.undo_stack.last();
            if last_transaction.is_some_and(|last| !self.history.may_group_after(last)) {
                for BufferState { buffer, .. } in self.buffers.values() {
                    buffer.update(cx, |buffer, _| {
                        buffer.finalize_last_transaction();
                    });
                }
            }
        }

        for BufferState { buffer, .. } in self.buffers.values() {
            buffer.update(cx, |buffer, _| buffer.start_transaction_at(now));
        }
        self.history.start_transaction(now)
    }

    pub fn last_transaction_id(&self, cx: &App) -> Option<TransactionId> {
        if let Some(buffer) = self.as_singleton() {
            buffer
                .read(cx)
                .peek_undo_stack()
                .map(|history_entry| history_entry.transaction_id())
        } else {
            let last_transaction = self.history.undo_stack.last()?;
            Some(last_transaction.id)
        }
    }

    pub fn end_transaction(&mut self, cx: &mut Context<Self>) -> Option<TransactionId> {
        self.end_transaction_at(Instant::now(), cx)
    }

    pub fn end_transaction_with_source(
        &mut self,
        source: BufferEditSource,
        cx: &mut Context<Self>,
    ) -> Option<TransactionId> {
        let now = Instant::now();
        if let Some(buffer) = self.as_singleton() {
            return buffer.update(cx, |buffer, cx| {
                buffer.end_transaction_with_source(source, cx)
            });
        }

        let mut buffer_transactions = HashMap::default();
        for BufferState { buffer, .. } in self.buffers.values() {
            if let Some(transaction_id) = buffer.update(cx, |buffer, cx| {
                buffer.end_transaction_with_source(source, cx)
            }) {
                buffer_transactions.insert(buffer.read(cx).remote_id(), transaction_id);
            }
        }

        if self.history.end_transaction(now, buffer_transactions) {
            let transaction_id = self.history.group().unwrap();
            Some(transaction_id)
        } else {
            None
        }
    }

    pub fn end_transaction_at(
        &mut self,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<TransactionId> {
        if let Some(buffer) = self.as_singleton() {
            return buffer.update(cx, |buffer, cx| buffer.end_transaction_at(now, cx));
        }

        let mut buffer_transactions = HashMap::default();
        for BufferState { buffer, .. } in self.buffers.values() {
            if let Some(transaction_id) =
                buffer.update(cx, |buffer, cx| buffer.end_transaction_at(now, cx))
            {
                buffer_transactions.insert(buffer.read(cx).remote_id(), transaction_id);
            }
        }

        if self.history.end_transaction(now, buffer_transactions) {
            let transaction_id = self.history.group().unwrap();
            Some(transaction_id)
        } else {
            None
        }
    }

    pub fn edited_ranges_for_transaction(
        &self,
        transaction_id: TransactionId,
        cx: &App,
    ) -> Vec<Range<MultiBufferOffset>> {
        let Some(transaction) = self.history.transaction(transaction_id) else {
            return Vec::new();
        };

        let snapshot = self.read(cx);
        let mut buffer_anchors = Vec::new();

        for (buffer_id, buffer_transaction) in &transaction.buffer_transactions {
            let Some(buffer) = self.buffer(*buffer_id) else {
                continue;
            };
            let Some(excerpt) = snapshot.first_excerpt_for_buffer(*buffer_id) else {
                continue;
            };
            let buffer_snapshot = buffer.read(cx).snapshot();

            for range in buffer
                .read(cx)
                .edited_ranges_for_transaction_id::<usize>(*buffer_transaction)
            {
                buffer_anchors.push(Anchor::in_buffer(
                    excerpt.path_key_index,
                    buffer_snapshot.anchor_at(range.start, Bias::Left),
                ));
                buffer_anchors.push(Anchor::in_buffer(
                    excerpt.path_key_index,
                    buffer_snapshot.anchor_at(range.end, Bias::Right),
                ));
            }
        }
        buffer_anchors.sort_unstable_by(|a, b| a.cmp(b, &snapshot));

        snapshot
            .summaries_for_anchors(buffer_anchors.iter())
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[s, e]| s..e)
            .collect::<Vec<_>>()
    }

    pub fn merge_transactions(
        &mut self,
        transaction: TransactionId,
        destination: TransactionId,
        cx: &mut Context<Self>,
    ) {
        if let Some(buffer) = self.as_singleton() {
            buffer.update(cx, |buffer, _| {
                buffer.merge_transactions(transaction, destination)
            });
        } else if let Some(transaction) = self.history.forget(transaction)
            && let Some(destination) = self.history.transaction_mut(destination)
        {
            for (buffer_id, buffer_transaction_id) in transaction.buffer_transactions {
                if let Some(destination_buffer_transaction_id) =
                    destination.buffer_transactions.get(&buffer_id)
                {
                    if let Some(state) = self.buffers.get(&buffer_id) {
                        state.buffer.update(cx, |buffer, _| {
                            buffer.merge_transactions(
                                buffer_transaction_id,
                                *destination_buffer_transaction_id,
                            )
                        });
                    }
                } else {
                    destination
                        .buffer_transactions
                        .insert(buffer_id, buffer_transaction_id);
                }
            }
        }
    }

    pub fn finalize_last_transaction(&mut self, cx: &mut Context<Self>) {
        self.history.finalize_last_transaction();
        for BufferState { buffer, .. } in self.buffers.values() {
            buffer.update(cx, |buffer, _| {
                buffer.finalize_last_transaction();
            });
        }
    }

    /// Adds the buffers' transactions to the history, and returns the IDs of the entries that it
    /// added for them.
    pub fn push_transaction<'a, T>(
        &mut self,
        buffer_transactions: T,
        cx: &Context<Self>,
    ) -> Vec<TransactionId>
    where
        T: IntoIterator<Item = (&'a Entity<Buffer>, &'a language::Transaction)>,
    {
        self.history
            .push_transaction(buffer_transactions, Instant::now(), &self.buffers, cx)
    }

    pub fn group_until_transaction(
        &mut self,
        transaction_id: TransactionId,
        cx: &mut Context<Self>,
    ) {
        if let Some(buffer) = self.as_singleton() {
            buffer.update(cx, |buffer, _| {
                buffer.group_until_transaction(transaction_id)
            });
        } else {
            self.history.group_until(transaction_id);
        }
    }
    pub fn undo(&mut self, cx: &mut Context<Self>) -> Option<TransactionId> {
        let mut transaction_id = None;
        if let Some(buffer) = self.as_singleton() {
            transaction_id = buffer.update(cx, |buffer, cx| buffer.undo(cx));
        } else {
            while let Some(transaction) = self.history.pop_undo() {
                let mut undone = false;
                for (buffer_id, buffer_transaction_id) in &mut transaction.buffer_transactions {
                    if let Some(BufferState { buffer, .. }) = self.buffers.get(buffer_id) {
                        undone |= buffer.update(cx, |buffer, cx| {
                            let undo_to = *buffer_transaction_id;
                            if transaction.is_external {
                                return buffer.undo_transaction(undo_to, cx);
                            }
                            if let Some(entry) = buffer.peek_undo_stack() {
                                *buffer_transaction_id = entry.transaction_id();
                            }
                            buffer.undo_to_transaction(undo_to, cx)
                        });
                    }
                }

                if undone {
                    transaction_id = Some(transaction.id);
                    break;
                }
            }
        }

        if let Some(transaction_id) = transaction_id {
            cx.emit(Event::TransactionUndone { transaction_id });
        }

        transaction_id
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) -> Option<TransactionId> {
        if let Some(buffer) = self.as_singleton() {
            return buffer.update(cx, |buffer, cx| buffer.redo(cx));
        }

        while let Some(transaction) = self.history.pop_redo() {
            let mut redone = false;
            for (buffer_id, buffer_transaction_id) in transaction.buffer_transactions.iter_mut() {
                if let Some(BufferState { buffer, .. }) = self.buffers.get(buffer_id) {
                    redone |= buffer.update(cx, |buffer, cx| {
                        let redo_to = *buffer_transaction_id;
                        if let Some(entry) = buffer.peek_redo_stack()
                            && !transaction.is_external
                        {
                            *buffer_transaction_id = entry.transaction_id();
                        }
                        buffer.redo_to_transaction(redo_to, cx)
                    });
                }
            }

            if redone {
                return Some(transaction.id);
            }
        }

        None
    }

    pub fn undo_transaction(&mut self, transaction_id: TransactionId, cx: &mut Context<Self>) {
        if let Some(buffer) = self.as_singleton() {
            buffer.update(cx, |buffer, cx| buffer.undo_transaction(transaction_id, cx));
        } else if let Some(transaction) = self.history.remove_from_undo(transaction_id) {
            for (buffer_id, transaction_id) in &transaction.buffer_transactions {
                if let Some(BufferState { buffer, .. }) = self.buffers.get(buffer_id) {
                    buffer.update(cx, |buffer, cx| {
                        buffer.undo_transaction(*transaction_id, cx)
                    });
                }
            }
        }
    }

    pub fn forget_transaction(&mut self, transaction_id: TransactionId, cx: &mut Context<Self>) {
        if let Some(buffer) = self.as_singleton() {
            buffer.update(cx, |buffer, _| {
                buffer.forget_transaction(transaction_id);
            });
        } else if let Some(transaction) = self.history.forget(transaction_id) {
            for (buffer_id, buffer_transaction_id) in transaction.buffer_transactions {
                if let Some(state) = self.buffers.get_mut(&buffer_id) {
                    state.buffer.update(cx, |buffer, _| {
                        buffer.forget_transaction(buffer_transaction_id);
                    });
                }
            }
        }
    }
}
