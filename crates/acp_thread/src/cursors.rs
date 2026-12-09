use agent_client_protocol::{schema::MaybeUndefined, v1::schema as acp_v1, v2::schema as acp_v2};
use anyhow::Result;
use collections::IndexMap;
use std::sync::Arc;

use crate::{AgentThreadEntry, AssistantMessageChunk, MessageIdentity, MessageKind};

#[derive(Clone, Debug, PartialEq, Eq)]
enum CursorEntity {
    Message(MessageKind, Arc<str>),
    ToolCall(Arc<str>),
    Compaction(Arc<str>),
}

/// The session cursors an agent announced for a thread. Zed only forks at the end of a
/// thread, so it keeps only the cursors that lie immediately after an entity, in the order
/// they were announced, with whether `session/fork` currently accepts each one.
#[derive(Default)]
pub(crate) struct SessionCursors {
    after: IndexMap<acp_v2::CursorId, (CursorEntity, bool)>,
}

impl SessionCursors {
    pub(crate) fn apply(&mut self, update: acp_v2::CursorUpdate) {
        let accepts_fork = match update.capabilities {
            MaybeUndefined::Undefined => None,
            MaybeUndefined::Null => Some(false),
            MaybeUndefined::Value(capabilities) => Some(capabilities.fork.is_some()),
        };
        if let Some((_, fork)) = self.after.get_mut(&update.cursor_id) {
            if let Some(accepts_fork) = accepts_fork {
                *fork = accepts_fork;
            }
            return;
        }
        // An anchor never changes after the first update, and a cursor first seen
        // without one can't be placed.
        if let Some(entity) = update.anchor.as_ref().and_then(entity_after) {
            self.after
                .insert(update.cursor_id, (entity, accepts_fork.unwrap_or(false)));
        }
    }

    /// The RFD has a client fork at the end of a session with the cursor that lies after
    /// the last entity it holds. Without one, it forks without a cursor.
    pub(crate) fn fork_cursor_at_end(
        &self,
        entries: &[AgentThreadEntry],
    ) -> Option<acp_v2::CursorId> {
        let last_entity = last_entity(entries)?;
        self.after
            .iter()
            .rev()
            .find(|(_, (entity, fork))| *fork && *entity == last_entity)
            .map(|(cursor_id, _)| cursor_id.clone())
    }
}

fn entity_after(anchor: &acp_v2::CursorAnchor) -> Option<CursorEntity> {
    let (entity, position) = match anchor {
        acp_v2::CursorAnchor::UserMessage(anchor) => (
            CursorEntity::Message(MessageKind::User, anchor.message_id.0.clone()),
            &anchor.position,
        ),
        acp_v2::CursorAnchor::AgentMessage(anchor) => (
            CursorEntity::Message(MessageKind::Assistant, anchor.message_id.0.clone()),
            &anchor.position,
        ),
        acp_v2::CursorAnchor::AgentThought(anchor) => (
            CursorEntity::Message(MessageKind::Thought, anchor.message_id.0.clone()),
            &anchor.position,
        ),
        acp_v2::CursorAnchor::SessionMessage(anchor) => (
            CursorEntity::Message(MessageKind::Session, anchor.message_id.0.clone()),
            &anchor.position,
        ),
        acp_v2::CursorAnchor::ToolCall(anchor) => (
            CursorEntity::ToolCall(anchor.tool_call_id.0.clone()),
            &anchor.position,
        ),
        acp_v2::CursorAnchor::Compaction(anchor) => (
            CursorEntity::Compaction(anchor.compaction_id.0.clone()),
            &anchor.position,
        ),
        _ => return None,
    };
    matches!(position, acp_v2::CursorAnchorPosition::After).then_some(entity)
}

/// Elicitations are not entities a cursor can be anchored to. When the last entity has no
/// ID from the agent, such as a v1 prompt the agent did not echo, no cursor lies after it.
fn last_entity(entries: &[AgentThreadEntry]) -> Option<CursorEntity> {
    let message = |kind, identity: &MessageIdentity| {
        let id = match identity {
            MessageIdentity::Keyed(id) => id.0.clone(),
            MessageIdentity::Legacy(id) => id.as_ref()?.0.clone(),
        };
        Some(CursorEntity::Message(kind, id))
    };
    match entries
        .iter()
        .rev()
        .find(|entry| !matches!(entry, AgentThreadEntry::Elicitation(_)))?
    {
        AgentThreadEntry::UserMessage(user_message) => {
            message(MessageKind::User, &user_message.identity)
        }
        AgentThreadEntry::AssistantMessage(assistant_message) => {
            match assistant_message.chunks.last()? {
                AssistantMessageChunk::Message { identity, .. } => {
                    message(MessageKind::Assistant, identity)
                }
                AssistantMessageChunk::Thought { identity, .. } => {
                    message(MessageKind::Thought, identity)
                }
            }
        }
        AgentThreadEntry::SessionMessage(session_message) => {
            message(MessageKind::Session, &session_message.identity)
        }
        AgentThreadEntry::ToolCall(tool_call) => {
            Some(CursorEntity::ToolCall(tool_call.id.0.clone()))
        }
        AgentThreadEntry::ContextCompaction(compaction) => {
            Some(CursorEntity::Compaction(compaction.id.0.clone()))
        }
        AgentThreadEntry::Elicitation(_) => None,
    }
}

/// The session cursors RFD gives `cursor_update` the same wire shape in v1 and v2.
pub(crate) fn update_from_v1(update: acp_v1::CursorUpdate) -> Result<acp_v2::CursorUpdate> {
    Ok(serde_json::from_value(serde_json::to_value(update)?)?)
}
