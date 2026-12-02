use super::*;
use editor::actions::{MoveToBeginning, MoveToEnd};
use futures::{FutureExt as _, future::Shared};
use gpui::FutureExt as _;
use settings::{GitCommitHistorySource, SettingsLocation};

const HISTORY_LIMIT: usize = 50;
const LOG_TIMEOUT: Duration = Duration::from_millis(750);

type HistoryRead = Shared<Task<Result<(), Arc<anyhow::Error>>>>;

#[derive(Default)]
struct InputHistory {
    entries: Option<Vec<String>>,
    pending: Vec<String>,
    read: Option<HistoryRead>,
    write: Option<Shared<Task<()>>>,
}

#[derive(Default)]
pub(super) struct CommitEditorHistory {
    source: GitCommitHistorySource,
    input: HashMap<String, InputHistory>,
    browse: Option<Browsing>,
    recall: Option<Recall>,
    log: Option<LogHistory>,
}

struct Browsing {
    entries: Arc<[String]>,
    index: usize,
    draft: String,
    displayed: String,
}

struct Recall {
    editor: Entity<Editor>,
    _focus_subscription: Subscription,
    _selection_subscription: Subscription,
    _task: Task<()>,
}

struct LogHistory {
    repository: Entity<Repository>,
    head: SharedString,
    entries: Arc<[String]>,
}

pub(crate) fn loading_commit_messages() -> impl IntoElement {
    h_flex()
        .id("loading-commit-messages")
        .gap_1()
        .child(ui::SpinnerLabel::new().size(LabelSize::Small))
        .child(Label::new("Loading commit messages…").size(LabelSize::Small))
}

fn add_message(entries: &mut Vec<String>, message: String) {
    if message.trim().is_empty() {
        return;
    }
    entries.retain(|entry| entry != &message);
    entries.insert(0, message);
    entries.truncate(HISTORY_LIMIT);
}

fn at_boundary(editor: &Entity<Editor>, older: bool, cx: &mut App) -> bool {
    editor.update(cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest_adjusted(&snapshot);
        editor.selections.count() == 1
            && selection.is_empty()
            && selection.start
                == if older {
                    language::Point::zero()
                } else {
                    editor.buffer().read(cx).read(cx).max_point()
                }
    })
}

impl GitPanel {
    pub(super) fn commit_history_settings(&self, cx: &App) -> (GitCommitHistorySource, bool) {
        let repository_root = self.active_repository.as_ref().and_then(|repository| {
            repository
                .read(cx)
                .repo_path_to_project_path(&RepoPath::from_rel_path(RelPath::empty()), cx)
        });
        let location = repository_root.as_ref().map(|root| SettingsLocation {
            worktree_id: root.worktree_id,
            path: &root.path,
        });
        let source = ProjectSettings::get(location, cx).git.commit_history_source;
        let pending = cx
            .global::<SettingsStore>()
            .is_settings_save_pending(location);
        (source, pending)
    }

    pub(super) fn sync_commit_history_settings(&mut self, cx: &mut Context<Self>) {
        let (source, pending) = self.commit_history_settings(cx);
        if self.editor_history.source != source {
            self.editor_history.source = source;
            self.cancel_editor_history(cx);
        } else if pending {
            self.cancel_history_recall(cx);
        }
    }

    pub(crate) fn commit_history_loading(&self, editor: &Entity<Editor>) -> bool {
        self.editor_history
            .recall
            .as_ref()
            .is_some_and(|recall| &recall.editor == editor)
    }

    pub(super) fn cancel_editor_history(&mut self, cx: &mut Context<Self>) {
        self.cancel_history_recall(cx);
        if let Some(browse) = self.editor_history.browse.take() {
            let buffer = self.commit_message_buffer(cx);
            if buffer.read(cx).text() == browse.displayed {
                buffer.update(cx, |buffer, cx| {
                    buffer.set_text(browse.draft, cx);
                });
            }
        }
    }

    fn cancel_history_recall(&mut self, cx: &mut Context<Self>) {
        if self.editor_history.recall.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn editor_history_buffer_edited(
        &mut self,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        self.cancel_history_recall(cx);
        if self
            .editor_history
            .browse
            .as_ref()
            .is_some_and(|browse| buffer.read(cx).text() != browse.displayed)
        {
            self.editor_history.browse = None;
        }
    }

    pub(super) fn commit_history_draft(&self, buffer: &Entity<Buffer>, cx: &App) -> String {
        let text = buffer.read(cx).text();
        self.editor_history
            .browse
            .as_ref()
            .filter(|browse| browse.displayed == text)
            .map_or(text, |browse| browse.draft.clone())
    }

    pub(super) fn invalidate_log_history(&mut self, cx: &mut Context<Self>) {
        self.editor_history.log = None;
        if self.commit_history_settings(cx).0 == GitCommitHistorySource::GitLog {
            self.cancel_editor_history(cx);
        }
    }

    pub(super) fn input_history_storage_key(
        &self,
        repository_path: &str,
        cx: &App,
    ) -> Option<String> {
        self.workspace
            .read_with(cx, |workspace, _| Self::serialization_key(workspace))
            .ok()
            .flatten()
            .map(|key| format!("commit-editor-history:{key}:{repository_path}"))
    }

    fn load_input_history(
        &mut self,
        repository_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<HistoryRead> {
        let storage_key = self.input_history_storage_key(repository_path, cx);
        let history = self
            .editor_history
            .input
            .entry(repository_path.to_owned())
            .or_default();
        if history.entries.is_some() {
            return None;
        }
        if let Some(read) = &history.read {
            return Some(read.clone());
        }
        let Some(storage_key) = storage_key else {
            history.entries = Some(std::mem::take(&mut history.pending));
            return None;
        };

        let database = KeyValueStore::global(cx);
        let repository_path = repository_path.to_owned();
        let read_path = repository_path.clone();
        let read = cx
            .spawn(async move |panel, cx| {
                let result = cx
                    .background_spawn(async move {
                        let mut entries = database
                            .read_kvp(&storage_key)?
                            .map(|value| serde_json::from_str::<Vec<String>>(&value))
                            .transpose()?
                            .unwrap_or_default();
                        entries.truncate(HISTORY_LIMIT);
                        anyhow::Ok(entries)
                    })
                    .await;

                panel
                    .update(cx, |panel, cx| {
                        let history = panel
                            .editor_history
                            .input
                            .entry(read_path.clone())
                            .or_default();
                        history.read = None;
                        match result {
                            Ok(mut entries) => {
                                let pending = std::mem::take(&mut history.pending);
                                let needs_write = !pending.is_empty();
                                for message in pending.into_iter().rev() {
                                    add_message(&mut entries, message);
                                }
                                history.entries = Some(entries);
                                if needs_write {
                                    panel.persist_input_history(&read_path, cx);
                                }
                                Ok(())
                            }
                            Err(error) => {
                                log::error!("Failed to load commit message history: {error:#}");
                                Err(Arc::new(error))
                            }
                        }
                    })
                    .map_err(Arc::new)?
            })
            .shared();
        self.editor_history
            .input
            .entry(repository_path)
            .or_default()
            .read = Some(read.clone());
        Some(read)
    }

    fn persist_input_history(&mut self, repository_path: &str, cx: &mut Context<Self>) {
        let Some(key) = self.input_history_storage_key(repository_path, cx) else {
            return;
        };
        let Some(history) = self.editor_history.input.get_mut(repository_path) else {
            return;
        };
        let Some(entries) = history.entries.clone() else {
            return;
        };
        let previous = history.write.take();
        let database = KeyValueStore::global(cx);
        let write = cx
            .spawn(async move |panel, cx| {
                if let Some(previous) = previous {
                    previous.await;
                }
                let result = cx
                    .background_spawn(async move {
                        database
                            .write_kvp(key, serde_json::to_string(&entries)?)
                            .await
                    })
                    .await;
                if let Err(error) = result {
                    log::error!("Could not save commit message history: {error:#}");
                    panel
                        .update(cx, |panel, cx| {
                            panel
                                .workspace
                                .update(cx, |workspace, cx| {
                                    workspace.show_error(
                                        format!("Could not save commit message history. {error}."),
                                        cx,
                                    );
                                })
                                .log_err();
                        })
                        .log_err();
                }
            })
            .shared();
        history.write = Some(write.clone());
        cx.spawn(async move |_, _| write.await).detach();
    }

    pub(super) fn record_commit_history(
        &mut self,
        repository_path: &str,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let history = self
            .editor_history
            .input
            .entry(repository_path.to_owned())
            .or_default();
        if let Some(entries) = history.entries.as_mut() {
            add_message(entries, message);
            self.persist_input_history(repository_path, cx);
        } else {
            add_message(&mut history.pending, message);
            self.load_input_history(repository_path, cx);
        }
    }

    pub(super) fn on_commit_history_navigation(
        &mut self,
        older: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.navigate_commit_editor_history(self.commit_editor.clone(), older, window, cx) {
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }

    pub(crate) fn navigate_commit_editor_history(
        &mut self,
        editor: Entity<Editor>,
        older: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_commit_history_settings(cx);
        let (source, pending) = self.commit_history_settings(cx);
        if pending
            || source == GitCommitHistorySource::Off
            || !editor.read(cx).is_focused(window)
            || editor.read(cx).read_only(cx)
            || !at_boundary(&editor, older, cx)
        {
            return false;
        }
        let Some(repository) = self.active_repository.clone() else {
            return false;
        };
        let Some(buffer) = repository.read(cx).commit_message_buffer().cloned() else {
            return false;
        };
        if editor.read(cx).buffer().read(cx).as_singleton().as_ref() != Some(&buffer) {
            return false;
        }

        if let Some(browse) = self.editor_history.browse.as_mut() {
            if older {
                if let Some(message) = browse.entries.get(browse.index + 1) {
                    browse.index += 1;
                    browse.displayed.clone_from(message);
                    replace_message(&editor, &browse.displayed, true, window, cx);
                }
            } else if let Some(index) = browse.index.checked_sub(1) {
                if let Some(message) = browse.entries.get(index) {
                    browse.index = index;
                    browse.displayed.clone_from(message);
                    replace_message(&editor, &browse.displayed, false, window, cx);
                }
            } else if let Some(browse) = self.editor_history.browse.take() {
                replace_message(&editor, &browse.draft, false, window, cx);
            }
            return true;
        }

        if !older {
            return false;
        }
        if self.editor_history.recall.is_some() {
            return true;
        }

        let repository_path = repository
            .read(cx)
            .work_directory_abs_path
            .to_string_lossy()
            .into_owned();
        let head = repository
            .read(cx)
            .head_commit
            .as_ref()
            .map(|head| head.sha.clone());
        let task = match source {
            GitCommitHistorySource::Off => return false,
            GitCommitHistorySource::InputHistory => {
                if let Some(read) = self.load_input_history(&repository_path, cx) {
                    RecallSource::Input(read)
                } else {
                    let entries = self.input_entries(&repository_path);
                    self.begin_browsing(&editor, &buffer, entries, window, cx);
                    return true;
                }
            }
            GitCommitHistorySource::GitLog => {
                let Some(head) = head.as_ref() else {
                    return false;
                };
                if let Some(log) = &self.editor_history.log
                    && log.repository == repository
                    && &log.head == head
                {
                    let entries = log.entries.clone();
                    self.begin_browsing(&editor, &buffer, entries, window, cx);
                    return true;
                }
                let Some(log_source) = Self::commit_history_log_source(&repository, cx) else {
                    return false;
                };
                RecallSource::Log(log_source)
            }
        };

        let focus_subscription =
            cx.on_focus_out(&editor.focus_handle(cx), window, |panel, _, _, cx| {
                panel.cancel_history_recall(cx);
            });
        let selection_subscription = cx.subscribe(&editor, |panel, editor, event, cx| {
            if matches!(event, editor::EditorEvent::SelectionsChanged { .. })
                && !at_boundary(&editor, true, cx)
            {
                panel.cancel_history_recall(cx);
            }
        });
        let pending_editor = editor.clone();
        let version = buffer.read(cx).version();
        let recall_task = cx.spawn_in(window, async move |panel, cx| {
            let result = match task {
                RecallSource::Input(read) => read
                    .await
                    .map(|()| None)
                    .map_err(|error| anyhow::anyhow!("{error:#}")),
                RecallSource::Log(log_source) => {
                    let executor = cx.background_executor().clone();
                    load_log_messages(repository.clone(), log_source, cx)
                        .with_timeout(LOG_TIMEOUT, &executor)
                        .await
                        .context("Timed out loading Git commit messages")
                        .flatten()
                        .map(Some)
                }
            };
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.cancel_history_recall(cx);
                    if panel.commit_history_settings(cx) != (source, false)
                        || panel.active_repository.as_ref() != Some(&repository)
                        || repository.read(cx).commit_message_buffer() != Some(&buffer)
                        || buffer.read(cx).version() != version
                        || !editor.read(cx).is_focused(window)
                        || !at_boundary(&editor, true, cx)
                        || (source == GitCommitHistorySource::GitLog
                            && repository
                                .read(cx)
                                .head_commit
                                .as_ref()
                                .map(|head| &head.sha)
                                != head.as_ref())
                    {
                        return;
                    }
                    match result {
                        Ok(log_entries) => {
                            let entries = if let (Some(entries), Some(head)) = (log_entries, head) {
                                panel.editor_history.log = Some(LogHistory {
                                    repository,
                                    head,
                                    entries: entries.clone(),
                                });
                                entries
                            } else {
                                panel.input_entries(&repository_path)
                            };
                            panel.begin_browsing(&editor, &buffer, entries, window, cx);
                        }
                        Err(error) => {
                            log::error!("Could not recall commit messages: {error:#}");
                            panel.workspace.update(cx, |workspace, cx| {
                                workspace.show_error(
                                    format!("Could not load commit messages. {error}. Press Up to retry."),
                                    cx,
                                );
                            }).log_err();
                        }
                    }
                })
                .log_err();
        });
        self.editor_history.recall = Some(Recall {
            editor: pending_editor,
            _focus_subscription: focus_subscription,
            _selection_subscription: selection_subscription,
            _task: recall_task,
        });
        cx.notify();
        true
    }

    fn input_entries(&self, repository_path: &str) -> Arc<[String]> {
        self.editor_history
            .input
            .get(repository_path)
            .and_then(|history| history.entries.clone())
            .unwrap_or_default()
            .into()
    }

    fn begin_browsing(
        &mut self,
        editor: &Entity<Editor>,
        buffer: &Entity<Buffer>,
        entries: Arc<[String]>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(message) = entries.first().cloned() else {
            return;
        };
        self.editor_history.browse = Some(Browsing {
            entries,
            index: 0,
            draft: buffer.read(cx).text(),
            displayed: message.clone(),
        });
        replace_message(editor, &message, true, window, cx);
    }
}

enum RecallSource {
    Input(HistoryRead),
    Log(LogSource),
}

fn replace_message(
    editor: &Entity<Editor>,
    message: &str,
    older: bool,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        editor.set_text(message, window, cx);
        if older {
            editor.move_to_beginning(&MoveToBeginning, window, cx);
        } else {
            editor.move_to_end(&MoveToEnd, window, cx);
        }
    });
}

async fn load_log_messages(
    repository: Entity<Repository>,
    source: LogSource,
    cx: &mut AsyncWindowContext,
) -> anyhow::Result<Arc<[String]>> {
    let order = LogOrder::DateOrder;
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    let _subscription = repository.update(cx, |repository, cx| {
        repository.retry_failed_graph_data(&source, order);
        let source = source.clone();
        cx.subscribe_self(move |_, event: &RepositoryEvent, _| {
            if matches!(event, RepositoryEvent::GraphEvent((event_source, event_order), _)
                if *event_source == source && *event_order == order)
                && let Err(error) = sender.unbounded_send(())
            {
                debug_assert!(error.is_disconnected());
            }
        })
    });
    let mut receiver = receiver;
    let commits = loop {
        let commits = repository.update(cx, |repository, cx| {
            let response = repository.graph_data(source.clone(), order, 0..HISTORY_LIMIT, cx);
            if let Some(error) = response.error {
                anyhow::bail!("{error}");
            }
            Ok(
                (!response.is_loading || response.commits.len() == HISTORY_LIMIT).then(|| {
                    response
                        .commits
                        .iter()
                        .map(|entry| entry.sha)
                        .collect::<Vec<_>>()
                }),
            )
        })?;
        if let Some(commits) = commits {
            break commits;
        }
        receiver
            .next()
            .await
            .context("Git history subscription closed")?;
    };

    let messages = repository.update(cx, |repository, cx| {
        commits
            .into_iter()
            .map(|sha| repository.fetch_commit_data(sha, true, cx).clone())
            .collect::<Vec<_>>()
    });
    let messages = futures::future::try_join_all(messages.into_iter().map(|message| async move {
        let commit = match message {
            CommitDataState::Loaded(commit) => commit,
            CommitDataState::Loading(Some(read)) => {
                read.await.context("Could not read Git commit data")?
            }
            CommitDataState::Loading(None) => anyhow::bail!("Could not request Git commit data"),
        };
        Ok(commit.message.to_string())
    }))
    .await?;
    Ok(messages.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_commit_editor_history_promotes_duplicates_and_caps_entries() {
        let mut entries = Vec::new();
        for index in 0..=HISTORY_LIMIT {
            add_message(&mut entries, format!("Message {index}"));
        }

        assert_eq!(entries.len(), HISTORY_LIMIT);
        assert_eq!(entries.last().map(String::as_str), Some("Message 1"));

        add_message(&mut entries, "Message 1".into());
        add_message(&mut entries, " \n".into());

        assert_eq!(entries.len(), HISTORY_LIMIT);
        assert_eq!(entries.first().map(String::as_str), Some("Message 1"));
        assert_eq!(entries.last().map(String::as_str), Some("Message 2"));
    }
}
