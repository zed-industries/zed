use super::*;
use language::{BufferEditSource, BufferEvent, BufferSnapshot, unified_diff};
use project::buffer_store::BufferStoreEvent;
use std::fmt::Write as _;
use util::markdown::{MarkdownCodeBlock, MarkdownInlineCode};

pub(crate) const PAIR_PROGRAMMING_DEBOUNCE: Duration = Duration::from_secs(3);
const MAX_BATCH_DIFF_LEN: usize = 32 * 1024;

/// ACP has no system prompt, so these rules are sent as part of the user's messages.
const PAIR_PROGRAMMING_RULES: &str = "\
<pair_programming_mode status=\"on\">
Zed's Pair Programming Mode is on. The user writes the code. You watch and comment in chat.

- When the user describes a feature, goal or plan, it is background for your comments on their \
edits. It is not a task for you, even if it is worded as a request (\"add X\", \"I want to \
build Y\"). Do not implement it and do not start on it. Reply with one or two sentences: \
confirm that you understand, and add a question or a risk only if it matters.
- Do not create, edit, move or delete files. Do not run commands that change anything. Do not \
delegate such work to other agents. You may read and search the project when a comment needs it.
- Answer direct questions briefly. Short code snippets in chat are fine. Do not write the whole \
solution unless the user asks to see it in chat.
- The user's edits arrive as diffs a few seconds after they pause. They are often unfinished and \
unsaved, so files on disk can be older than the diff. Do not report code that is only incomplete.
- Most edits need no comment. Comment only on a bug, a risk in code that is already written, or a \
conflict with the stated goal. Do not comment on what is still missing, on what the user may do \
next, or on style. Use at most a few sentences, and do not repeat a comment you already made.
- When an edit needs no comment, reply with exactly `[skip]` and nothing else. Zed hides that \
reply. Do not write \"No comment\", \"Nothing to flag\" or a summary of the edit instead, because \
any other text interrupts the user. Never combine `[skip]` with a comment.
- `[skip]` is only for messages that start with \"My latest edits:\". Always answer any other \
message with text, because the user wrote it and waits for a reply.
- If the user wants you to make changes yourself, tell them to turn off Pair Programming Mode \
first.

These rules apply until a message says that the mode is off.
</pair_programming_mode>";

/// An empty reply would be simpler, but Claude Code answers it with a request to write something.
const SKIP_REPLY: &str = "[skip]";

const PAIR_PROGRAMMING_RULES_START: &str = "<pair_programming_mode status=\"on\">";

const PAIR_PROGRAMMING_ENDED: &str = "\
<pair_programming_mode status=\"off\">
Zed's Pair Programming Mode is now off and its rules no longer apply. Work normally.
</pair_programming_mode>";

struct UserEdit {
    before: BufferSnapshot,
    after: BufferSnapshot,
}

struct TrackedBuffer {
    baseline: BufferSnapshot,
    edited: Option<BufferSnapshot>,
    /// Kept apart, because a diff across a change that the user didn't make, such as an edit by
    /// the agent, would report that change as the user's.
    earlier_edits: Vec<UserEdit>,
    _subscription: Subscription,
}

impl TrackedBuffer {
    fn new(buffer: &Entity<Buffer>, window: &mut Window, cx: &mut Context<ThreadView>) -> Self {
        Self {
            baseline: buffer.read(cx).snapshot(),
            edited: None,
            earlier_edits: Vec::new(),
            _subscription: cx.subscribe_in(
                buffer,
                window,
                ThreadView::handle_pair_programming_buffer_event,
            ),
        }
    }

    fn has_edits(&self) -> bool {
        self.edited.is_some() || !self.earlier_edits.is_empty()
    }

    fn rebase(&mut self, snapshot: BufferSnapshot) {
        let before = std::mem::replace(&mut self.baseline, snapshot);
        if let Some(after) = self.edited.take() {
            self.earlier_edits.push(UserEdit { before, after });
        }
    }

    fn take_edits(&mut self) -> Vec<UserEdit> {
        if let Some(edited) = self.edited.clone() {
            self.rebase(edited);
        }
        std::mem::take(&mut self.earlier_edits)
    }
}

pub(crate) struct PairProgramming {
    buffers: IndexMap<gpui::EntityId, TrackedBuffer>,
    send_task: Option<Task<()>>,
    _buffer_store_subscription: Subscription,
}

impl ThreadView {
    pub(crate) fn is_pair_programming(&self) -> bool {
        self.pair_programming.is_some()
    }

    pub(crate) fn toggle_pair_programming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_subagent() {
            return;
        }
        let enable = self.pair_programming.is_none();
        self.pair_programming = if enable {
            let Some(project) = self.project.upgrade() else {
                return;
            };
            let buffer_store = project.read(cx).buffer_store().clone();
            let open_buffers = buffer_store.read(cx).buffers().collect::<Vec<_>>();
            Some(PairProgramming {
                buffers: open_buffers
                    .iter()
                    .map(|buffer| (buffer.entity_id(), TrackedBuffer::new(buffer, window, cx)))
                    .collect(),
                send_task: None,
                _buffer_store_subscription: cx.subscribe_in(
                    &buffer_store,
                    window,
                    |this, _, event: &BufferStoreEvent, window, cx| {
                        if let BufferStoreEvent::BufferAdded(buffer) = event {
                            let tracked = TrackedBuffer::new(buffer, window, cx);
                            if let Some(pair_programming) = &mut this.pair_programming {
                                pair_programming.buffers.insert(buffer.entity_id(), tracked);
                            }
                        }
                    },
                ),
            })
        } else {
            None
        };
        if let Some(thread) = self.as_native_thread(cx) {
            thread.update(cx, |thread, _| thread.set_pair_programming(enable));
        }
        telemetry::event!("Pair Programming Toggled", enabled = enable);
        cx.notify();
    }

    pub(super) fn take_pair_programming_rules(&mut self, cx: &App) -> Option<acp_v2::ContentBlock> {
        let resend = std::mem::take(&mut self.resend_pair_programming_rules);
        // Read from the thread, so that this is also right after messages were removed from it.
        let mut was_compacted = false;
        let mut was_on = None;
        for entry in self.thread.read(cx).entries().iter().rev() {
            match entry {
                AgentThreadEntry::ContextCompaction(compaction) => {
                    was_compacted |=
                        compaction.status == acp_thread::ContextCompactionStatus::Completed;
                }
                AgentThreadEntry::UserMessage(message) => {
                    let rules =
                        message.content.source_blocks().iter().rev().find_map(
                            |block| match block {
                                acp_v2::ContentBlock::Text(text)
                                    if acp_thread::content::is_assistant_only_text(block) =>
                                {
                                    Some(text.text.as_str())
                                }
                                _ => None,
                            },
                        );
                    if let Some(rules) = rules {
                        was_on = Some(rules.starts_with(PAIR_PROGRAMMING_RULES_START));
                        break;
                    }
                }
                _ => {}
            }
        }
        let rules = match (self.is_pair_programming(), was_on) {
            (true, Some(true)) if !was_compacted && !resend => return None,
            (true, _) => PAIR_PROGRAMMING_RULES,
            (false, Some(was_on)) if was_on || resend => PAIR_PROGRAMMING_ENDED,
            (false, _) => return None,
        };
        Some(acp_thread::content::assistant_only_text(rules))
    }

    /// The list caches entry heights, so it must be told when a hidden turn gets something to
    /// show and when edits are added to a row.
    pub(super) fn sync_pair_programming_row(&mut self, cx: &App) {
        let entries = self.thread.read(cx).entries();
        let latest_turn = latest_user_message(entries, entries.len())
            .filter(|&index| is_edits(entries, index))
            .map(|index| (index, is_quiet_turn(entries, index, cx)));
        if self.latest_pair_programming_turn == latest_turn {
            return;
        }
        self.latest_pair_programming_turn = latest_turn;
        if let Some((mut row_index, _)) = latest_turn {
            while is_hidden_entry(entries, row_index, cx)
                && let Some(previous) = latest_user_message(entries, row_index)
            {
                row_index = previous;
            }
            self.list_state
                .remeasure_items(row_index..self.list_state.item_count());
        }
    }

    pub(super) fn is_quiet_pair_programming_turn(&self, cx: &App) -> bool {
        let entries = self.thread.read(cx).entries();
        latest_user_message(entries, entries.len())
            .is_some_and(|index| is_edits(entries, index) && is_quiet_turn(entries, index, cx))
    }

    pub(super) fn toggle_pair_programming_edits(
        &mut self,
        entry_ix: usize,
        cx: &mut Context<Self>,
    ) {
        // Following the tail would scroll past the start of the diffs the user just opened.
        if !self.entry_view_state.read(cx).is_edits_expanded(entry_ix) {
            self.list_state.pause_following_tail();
        }
        self.entry_view_state.update(cx, |state, _| {
            state.toggle_edits_expansion(entry_ix);
        });
        self.list_state.remeasure_items(entry_ix..entry_ix + 1);
        cx.notify();
    }

    pub(super) fn render_pair_programming_edits(
        &self,
        entry_ix: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let entries = self.thread.read(cx).entries();
        let messages = edits_in_row(entries, entry_ix, cx);
        let is_expanded = self.entry_view_state.read(cx).is_edits_expanded(entry_ix);
        let label = match messages.len() {
            1 => "Sent 1 edit".to_string(),
            count => format!("Sent {count} edits"),
        };

        v_flex()
            .px_4()
            .py_1()
            .gap_1p5()
            .w_full()
            .child(
                h_flex().child(
                    Button::new(("pair-programming-edits", entry_ix), label)
                        .label_size(LabelSize::Small)
                        .color(Color::Muted)
                        .start_icon(
                            Icon::new(IconName::Pencil)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .end_icon(
                            Icon::new(if is_expanded {
                                IconName::ChevronUp
                            } else {
                                IconName::ChevronDown
                            })
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.toggle_pair_programming_edits(entry_ix, cx);
                        })),
                ),
            )
            .when(is_expanded, |this| {
                this.children(
                    messages
                        .into_iter()
                        .flat_map(|message| message.content.markdowns())
                        .map(|markdown| {
                            div().px_1().text_ui(cx).child(self.render_markdown(
                                markdown.clone(),
                                MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                                cx,
                            ))
                        }),
                )
            })
            .into_any_element()
    }

    /// Agents can be set up to edit without asking for permission, so refusing permission is not
    /// enough.
    pub(super) fn stop_pair_programming_edit(
        &mut self,
        thread: &Entity<AcpThread>,
        entry_index: usize,
        is_new_entry: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.is_pair_programming() {
            return;
        }
        let Some(AgentThreadEntry::ToolCall(call)) = thread.read(cx).entries().get(entry_index)
        else {
            return;
        };
        // Completed calls are still updated later, for example when their diff changes.
        let can_stop = match call.status() {
            ToolCallStatus::Pending
            | ToolCallStatus::WaitingForConfirmation
            | ToolCallStatus::InProgress
            | ToolCallStatus::Paused => true,
            ToolCallStatus::Completed => is_new_entry,
            ToolCallStatus::Failed | ToolCallStatus::Rejected | ToolCallStatus::Canceled => false,
        };
        if !can_stop
            || !matches!(
                call.kind(),
                acp_v2::ToolKind::Edit | acp_v2::ToolKind::Delete | acp_v2::ToolKind::Move
            )
        {
            return;
        }
        self.cancel_generation(cx);
        self.thread.update(cx, |thread, cx| {
            thread.push_notice(
                acp_v2::Notice::new(
                    acp_v2::NoticeSeverity::Warning,
                    "Stopped the agent from changing files",
                )
                .description(
                    "Pair Programming Mode only allows comments. Turn it off to let the agent make changes.",
                ),
                cx,
            );
        });
    }

    pub(super) fn refuse_pair_programming_permission(
        &mut self,
        thread: &Entity<AcpThread>,
        request_id: PermissionRequestId,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_pair_programming() {
            return false;
        }
        thread.update(cx, |thread, cx| {
            let Some(request) = thread.permission_request(request_id) else {
                return false;
            };
            let tool_call_id = request.legacy_tool_call_id().or_else(|| {
                match request.generic_request()?.subject.as_ref()? {
                    acp_v2::RequestPermissionSubject::ToolCall(subject) => {
                        Some(&subject.tool_call.tool_call_id)
                    }
                    _ => None,
                }
            });
            let is_change = tool_call_id
                .and_then(|id| thread.tool_call(id))
                .is_some_and(|(_, call)| {
                    matches!(
                        call.kind(),
                        acp_v2::ToolKind::Edit
                            | acp_v2::ToolKind::Delete
                            | acp_v2::ToolKind::Move
                            | acp_v2::ToolKind::Execute
                    )
                });
            if !is_change {
                return false;
            }
            let rejection = request
                .legacy_options()
                .and_then(|options| {
                    options.first_option_of_kind(acp_v2::PermissionOptionKind::RejectOnce)
                })
                .map(|option| {
                    acp_thread::SelectedPermissionOutcome::new(
                        option.option_id.clone(),
                        option.kind.clone(),
                    )
                });
            match rejection {
                Some(outcome) => thread.authorize_permission_request(request_id, outcome, cx),
                None => thread.cancel_permission_request(request_id, cx),
            }
            true
        })
    }

    fn handle_pair_programming_buffer_event(
        &mut self,
        buffer: &Entity<Buffer>,
        event: &BufferEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BufferEvent::Edited { source } = event else {
            return;
        };
        let Some(tracked) = self
            .pair_programming
            .as_mut()
            .and_then(|pair_programming| pair_programming.buffers.get_mut(&buffer.entity_id()))
        else {
            return;
        };
        let buffer = buffer.read(cx);
        // Reloading a file from disk is reported as a user edit, but only a reload leaves the
        // buffer at its saved version.
        let is_reload = *buffer.saved_version() == buffer.version();
        if *source == BufferEditSource::User && !is_reload {
            tracked.edited = Some(buffer.snapshot());
            self.schedule_pair_programming_send(window, cx);
        } else {
            tracked.rebase(buffer.snapshot());
        }
    }

    fn schedule_pair_programming_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(PAIR_PROGRAMMING_DEBOUNCE)
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.can_send_pair_programming_edits(cx) {
                    this.send_pair_programming_edits(window, cx);
                } else {
                    this.schedule_pair_programming_send(window, cx);
                }
            })
            .ok();
        });
        if let Some(pair_programming) = &mut self.pair_programming {
            pair_programming.send_task = Some(task);
        }
    }

    /// Edits wait while a message could interrupt something: sending clears the current error
    /// and the review of an external prompt, and collapses the message editor.
    fn can_send_pair_programming_edits(&self, cx: &App) -> bool {
        self.thread.read(cx).foreground_activity() == ForegroundActivity::Idle
            && !self.is_loading_contents
            && self.message_queue.is_empty()
            && self.thread_error.is_none()
            && !self.show_external_source_prompt_warning
            && !self.external_source_prompt_needs_review
            && !self.editor_expanded
    }

    fn send_pair_programming_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(pair_programming), Some(project)) =
            (&mut self.pair_programming, self.project.upgrade())
        else {
            return;
        };
        let project = project.read(cx);
        let mut edits = Vec::new();
        for tracked in pair_programming.buffers.values_mut() {
            if !tracked.has_edits() {
                continue;
            }
            for edit in tracked.take_edits() {
                let Some(file) = edit.after.file() else {
                    continue;
                };
                let is_in_project = project
                    .worktree_for_id(file.worktree_id(cx), cx)
                    .is_some_and(|worktree| worktree.read(cx).is_visible());
                if is_in_project && !file.is_private() {
                    edits.push((file.full_path(cx).to_string_lossy().into_owned(), edit));
                }
            }
        }
        if edits.is_empty() {
            return;
        }

        let prompt = cx.background_spawn(async move {
            Ok(pair_programming_prompt(edits)
                .map(|prompt| (vec![acp_v2::ContentBlock::from(prompt)], Vec::new())))
        });
        cx.emit(AcpThreadViewEvent::Interacted);
        self.send_content(prompt, false, window, cx);
    }
}

fn latest_user_message(entries: &[AgentThreadEntry], end: usize) -> Option<usize> {
    entries
        .get(..end)?
        .iter()
        .rposition(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
}

pub(super) fn is_edits(entries: &[AgentThreadEntry], index: usize) -> bool {
    matches!(
        entries.get(index),
        Some(AgentThreadEntry::UserMessage(message)) if message.is_pair_programming_edits()
    )
}

/// Also matches the start of the reply, so that it stays hidden while it streams in.
pub(super) fn is_skip_reply(block: &acp_thread::MessageContent, cx: &App) -> bool {
    !block.visible_content(cx) || SKIP_REPLY.starts_with(block.to_markdown(cx).trim())
}

/// A turn with commands or changes is never quiet, because the user must be able to see what was
/// done.
fn is_quiet_turn(entries: &[AgentThreadEntry], index: usize, cx: &App) -> bool {
    entries
        .iter()
        .skip(index + 1)
        .take_while(|entry| !matches!(entry, AgentThreadEntry::UserMessage(_)))
        .all(|entry| match entry {
            AgentThreadEntry::AssistantMessage(message) => {
                message.chunks.iter().all(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. } => is_skip_reply(block, cx),
                    AssistantMessageChunk::Thought { .. } => true,
                })
            }
            AgentThreadEntry::ToolCall(call) => {
                call.authorization_id().is_none()
                    && matches!(
                        call.kind(),
                        acp_v2::ToolKind::Read
                            | acp_v2::ToolKind::Search
                            | acp_v2::ToolKind::Fetch
                            | acp_v2::ToolKind::Think
                    )
            }
            _ => false,
        })
}

pub(super) fn is_hidden_entry(entries: &[AgentThreadEntry], index: usize, cx: &App) -> bool {
    if matches!(entries.get(index), Some(AgentThreadEntry::UserMessage(_)))
        && !is_edits(entries, index)
    {
        return false;
    }
    latest_user_message(entries, index).is_some_and(|message_index| {
        is_edits(entries, message_index) && is_quiet_turn(entries, message_index, cx)
    })
}

fn edits_in_row<'a>(
    entries: &'a [AgentThreadEntry],
    row_index: usize,
    cx: &App,
) -> Vec<&'a acp_thread::UserMessage> {
    let mut messages = Vec::new();
    for (index, entry) in entries.iter().enumerate().skip(row_index) {
        if let AgentThreadEntry::UserMessage(message) = entry {
            if !message.is_pair_programming_edits()
                || (index != row_index && !is_hidden_entry(entries, index, cx))
            {
                break;
            }
            messages.push(message);
        }
    }
    messages
}

fn pair_programming_prompt(edits: Vec<(String, UserEdit)>) -> Option<String> {
    let mut diffs = String::new();
    for (path, edit) in edits {
        let diff = unified_diff(&edit.before.text(), &edit.after.text());
        if diff.is_empty() {
            continue;
        }
        if !diffs.is_empty() {
            diffs.push_str("\n\n");
        }
        let path = MarkdownInlineCode(&path);
        let result = if diffs.len() + diff.len() > MAX_BATCH_DIFF_LEN {
            write!(diffs, "{path}: diff omitted because it is too large.")
        } else {
            let diff = MarkdownCodeBlock {
                tag: "diff",
                text: &diff,
            };
            write!(diffs, "{path}\n\n{diff}")
        };
        result.log_err();
    }
    (!diffs.is_empty()).then(|| format!("My latest edits:\n\n{diffs}"))
}
