use agent_client_protocol::{schema::MaybeUndefined, v2::schema as acp_v2};
use collections::IndexMap;

use crate::{AgentThreadEntry, MessageIdentity, MessageKind, MessageLocation};

#[derive(Default)]
pub(crate) struct SessionCursors {
    by_id: IndexMap<acp_v2::CursorId, Cursor>,
}

// Entries only grow at the end until a rewind. One assistant entry can contain
// several independently anchored messages and thoughts.
struct Cursor {
    entry_index: usize,
    chunk_index: usize,
    after: bool,
    fork: bool,
    rewind: bool,
}

impl SessionCursors {
    pub(super) fn apply(
        &mut self,
        update: acp_v2::CursorUpdate,
        entries: &[AgentThreadEntry],
    ) -> Option<usize> {
        let cursor = if let Some(cursor) = self.by_id.get_mut(&update.cursor_id) {
            cursor
        } else {
            let cursor = Cursor::locate(update.anchor?, entries)?;
            self.by_id.entry(update.cursor_id).or_insert(cursor)
        };
        let was_rewindable = cursor.rewind;
        (cursor.fork, cursor.rewind) = match update.capabilities {
            MaybeUndefined::Undefined => return None,
            MaybeUndefined::Null => (false, false),
            MaybeUndefined::Value(capabilities) => {
                (capabilities.fork.is_some(), capabilities.rewind.is_some())
            }
        };
        if was_rewindable != cursor.rewind {
            return cursor.next_entry(entries);
        }
        None
    }

    pub(super) fn fork_cursor_at_end(
        &self,
        entries: &[AgentThreadEntry],
    ) -> Option<acp_v2::CursorId> {
        self.by_id
            .iter()
            .rev()
            .find(|(_, cursor)| cursor.fork && cursor.next_entry(entries) == Some(entries.len()))
            .map(|(id, _)| id.clone())
    }

    pub(super) fn rewind_cursor_before(
        &self,
        index: usize,
        entries: &[AgentThreadEntry],
    ) -> Option<acp_v2::CursorId> {
        self.by_id
            .iter()
            .rev()
            .find(|(_, cursor)| cursor.rewind && cursor.next_entry(entries) == Some(index))
            .map(|(id, _)| id.clone())
    }

    pub(super) fn take_rewind(
        &mut self,
        id: &acp_v2::CursorId,
        entries: &[AgentThreadEntry],
    ) -> Option<(usize, usize)> {
        Some(self.by_id.shift_remove(id)?.boundary(entries))
    }

    pub(super) fn truncate(&mut self, entries: &[AgentThreadEntry]) {
        self.by_id
            .retain(|_, cursor| match entries.get(cursor.entry_index) {
                Some(AgentThreadEntry::AssistantMessage(message)) => {
                    cursor.chunk_index < message.chunks.len()
                }
                Some(_) => true,
                None => false,
            });
    }
}

impl Cursor {
    fn locate(anchor: acp_v2::CursorAnchor, entries: &[AgentThreadEntry]) -> Option<Self> {
        use acp_v2::CursorAnchor;
        let message = |kind, anchor: acp_v2::CursorMessageAnchor| {
            let location = MessageLocation::find(entries, kind, |identity| match identity {
                MessageIdentity::Keyed(id) => *id == anchor.message_id,
                MessageIdentity::Legacy(id) => {
                    id.as_ref().is_some_and(|id| id.0 == anchor.message_id.0)
                }
            })?;
            let chunk_index = match location {
                MessageLocation::Assistant { chunk_index, .. } => chunk_index,
                _ => 0,
            };
            Some((location.entry_index(), chunk_index, anchor.position))
        };
        let (entry_index, chunk_index, position) = match anchor {
            CursorAnchor::UserMessage(anchor) => message(MessageKind::User, anchor)?,
            CursorAnchor::AgentMessage(anchor) => message(MessageKind::Assistant, anchor)?,
            CursorAnchor::AgentThought(anchor) => message(MessageKind::Thought, anchor)?,
            CursorAnchor::SessionMessage(anchor) => message(MessageKind::Session, anchor)?,
            CursorAnchor::ToolCall(anchor) => {
                let index = entries.iter().rposition(|entry| {
                    matches!(entry, AgentThreadEntry::ToolCall(call) if call.id == anchor.tool_call_id)
                })?;
                (index, 0, anchor.position)
            }
            CursorAnchor::Compaction(anchor) => {
                let index = entries.iter().rposition(|entry| {
                    matches!(entry, AgentThreadEntry::ContextCompaction(compaction) if compaction.id.0 == anchor.compaction_id.0)
                })?;
                (index, 0, anchor.position)
            }
            _ => return None,
        };
        let after = match position {
            acp_v2::CursorAnchorPosition::Before => false,
            acp_v2::CursorAnchorPosition::After => true,
            _ => return None,
        };
        Some(Self {
            entry_index,
            chunk_index,
            after,
            fork: false,
            rewind: false,
        })
    }

    // Later chunks can extend an assistant entry after the cursor was announced.
    fn boundary(&self, entries: &[AgentThreadEntry]) -> (usize, usize) {
        if !self.after {
            return (self.entry_index, self.chunk_index);
        }
        if let Some(AgentThreadEntry::AssistantMessage(message)) = entries.get(self.entry_index)
            && self.chunk_index + 1 < message.chunks.len()
        {
            return (self.entry_index, self.chunk_index + 1);
        }
        (self.entry_index + 1, 0)
    }

    // Elicitations have a row in Zed but aren't entities in the ACP timeline.
    fn next_entry(&self, entries: &[AgentThreadEntry]) -> Option<usize> {
        let (mut index, 0) = self.boundary(entries) else {
            return None;
        };
        while matches!(entries.get(index), Some(AgentThreadEntry::Elicitation(_))) {
            index += 1;
        }
        Some(index)
    }
}
