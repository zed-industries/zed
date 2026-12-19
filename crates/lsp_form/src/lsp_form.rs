//! UI for the experimental LSP interactive refactoring proposal.
//!
//! https://go.googlesource.com/proposal/+/refs/heads/master/design/76331-lsp-interactive-refactoring.md

use std::{
    path::Path,
    str::FromStr,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Result, anyhow};
use futures::channel::oneshot;
use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use fuzzy_nucleo::{MaxResults, PathMatch, PathMatchOptions, match_path_sets};
use gpui::{
    App, AsyncApp, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Task, WeakEntity, Window,
};
use lsp::{
    LanguageServer,
    interactive_refactoring::{
        FileExistence, FileType, FormAnswer, FormEnumEntry, FormField, FormFieldType, ListEnum,
        ListEnumParams,
    },
};
use picker::{Picker, PickerDelegate};
use project::{Candidates, PathMatchCandidateSet, Project, WorktreeId};
use serde_json::Value;
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use workspace::{ModalView, Workspace};

pub fn init(cx: &mut App) {
    cx.observe_new(LspForm::register).detach();
}

pub struct LspForm {
    pickers: Vec<Entity<Picker<LspFormFieldDelegate>>>,
    current_picker: usize,
    answers: Vec<FormAnswer>,
    tx: Option<oneshot::Sender<Vec<FormAnswer>>>,
}

impl LspForm {
    pub fn new(
        project: Entity<Project>,
        server: Arc<LanguageServer>,
        request_timeout: Duration,
        fields: Vec<FormField>,
        previous_answers: Vec<FormAnswer>,
        tx: oneshot::Sender<Vec<FormAnswer>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = cx.weak_entity();
        let pickers: Vec<_> = fields
            .iter()
            .filter(|field| {
                field.error.is_some()
                    || !previous_answers.iter().any(|answer| answer.id == field.id)
            })
            .enumerate()
            .map(|(ix, field)| {
                let prefill = previous_answers
                    .iter()
                    .find(|answer| answer.id == field.id)
                    .map(|answer| &answer.value)
                    .or(field.default.as_ref());

                cx.new(|cx| {
                    let picker = Picker::uniform_list(
                        LspFormFieldDelegate::new(
                            project.clone(),
                            server.clone(),
                            request_timeout,
                            form.clone(),
                            ix,
                            field.clone(),
                        ),
                        window,
                        cx,
                    );
                    match &field.field_type {
                        FormFieldType::String | FormFieldType::Unsupported => {
                            if let Some(Value::String(value)) = prefill {
                                picker.set_query(value, window, cx);
                            }
                        }
                        FormFieldType::Bool => {
                            if let Some(Value::Bool(value)) = prefill {
                                picker.set_query(if *value { "Yes" } else { "No" }, window, cx);
                            }
                        }
                        FormFieldType::Number => {
                            if let Some(Value::Number(value)) = prefill {
                                picker.set_query(&value.to_string(), window, cx);
                            }
                        }
                        FormFieldType::File { .. } => {
                            if let Some(Value::String(value)) = prefill {
                                if let Some(path) = lsp::Uri::from_str(value)
                                    .ok()
                                    .and_then(|uri| uri.to_file_path().ok())
                                {
                                    let relative = project
                                        .read(cx)
                                        .worktrees(cx)
                                        .find_map(|worktree| {
                                            path.strip_prefix(worktree.read(cx).abs_path()).ok()
                                        })
                                        .unwrap_or(path.as_path());
                                    picker.set_query(&relative.to_string_lossy(), window, cx);
                                }
                            }
                        }
                        _ => {}
                    };
                    picker
                })
            })
            .collect();

        Self {
            pickers,
            answers: previous_answers,
            current_picker: 0,
            tx: Some(tx),
        }
    }

    fn register(workspace: &mut Workspace, _: Option<&mut Window>, cx: &mut Context<Workspace>) {
        workspace
            .project()
            .read(cx)
            .lsp_store()
            .update(cx, |lsp_store, _| {
                lsp_store.set_form_delegate(Arc::new(LspForm::show_form));
            })
    }

    fn show_form(
        server: Arc<LanguageServer>,
        request_timeout: Duration,
        fields: Vec<FormField>,
        previous_answers: Vec<FormAnswer>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Vec<FormAnswer>>> {
        let (tx, rx) = oneshot::channel();

        let result = cx.update(|cx| {
            let multi_workspace = cx
                .active_window()
                .and_then(|window| window.downcast::<workspace::MultiWorkspace>())
                .ok_or_else(|| anyhow!("no active workspace window"))?;
            multi_workspace.update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let project = workspace.project().clone();
                    workspace.toggle_modal(window, cx, |window, cx| {
                        LspForm::new(
                            project,
                            server,
                            request_timeout,
                            fields,
                            previous_answers,
                            tx,
                            window,
                            cx,
                        )
                    });
                });
            })?;
            Ok(())
        });

        match result {
            Ok(()) => cx.spawn(async move |_| rx.await.map_err(anyhow::Error::new)),
            Err(err) => Task::ready(Err(err)),
        }
    }

    fn advance(&mut self, answer: FormAnswer, window: &mut Window, cx: &mut Context<Self>) {
        match self
            .answers
            .iter()
            .position(|existing| existing.id == answer.id)
        {
            Some(i) => self.answers[i] = answer,
            None => self.answers.push(answer),
        }

        if self.current_picker + 1 < self.pickers.len() {
            self.current_picker += 1;
            let handle = self.pickers[self.current_picker].focus_handle(cx);
            window.focus(&handle, cx);
            cx.notify();
        } else {
            if let Some(tx) = self.tx.take() {
                tx.send(self.answers.clone()).ok();
            }
            cx.emit(DismissEvent);
        }
    }
}

impl Render for LspForm {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("LspForm")
            .child(self.pickers[self.current_picker].clone())
    }
}

impl Focusable for LspForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.pickers[self.current_picker].focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for LspForm {}
impl ModalView for LspForm {}

struct LspFormFieldDelegate {
    project: Entity<Project>,
    server: Arc<LanguageServer>,
    request_timeout: Duration,
    form: WeakEntity<LspForm>,
    field_index: usize,
    field: FormField,
    query: String,
    entries: Vec<FormEnumEntry>,
    matches: Vec<StringMatch>,
    path_matches: Vec<PathMatch>,
    selected_index: usize,
    error: Option<String>,
}

impl LspFormFieldDelegate {
    fn new(
        project: Entity<Project>,
        server: Arc<LanguageServer>,
        request_timeout: Duration,
        form: WeakEntity<LspForm>,
        field_index: usize,
        field: FormField,
    ) -> Self {
        LspFormFieldDelegate {
            project,
            server,
            request_timeout,
            form,
            field_index,
            field,
            query: String::new(),
            entries: Vec::new(),
            matches: Vec::new(),
            path_matches: Vec::new(),
            selected_index: 0,
            error: None,
        }
    }

    fn update_matches_with_candidates(
        &mut self,
        query: String,
        candidates: Arc<Vec<StringMatchCandidate>>,
        window: &mut Window,
        cx: &mut Context<picker::Picker<Self>>,
    ) -> gpui::Task<()> {
        let background = cx.background_executor().clone();

        cx.spawn_in(window, async move |picker, cx| {
            let matches = if query.is_empty() {
                candidates
                    .iter()
                    .enumerate()
                    .map(|(index, candidate)| StringMatch {
                        candidate_id: index,
                        string: candidate.string.clone(),
                        positions: Vec::new(),
                        score: 0.0,
                    })
                    .collect()
            } else {
                match_strings(
                    candidates,
                    &query,
                    false,
                    true,
                    100,
                    Arc::new(AtomicBool::new(false)),
                    background,
                )
                .await
            };

            picker
                .update_in(cx, |picker, window, cx| {
                    picker.delegate.matches = matches;
                    picker.set_selected_index(0, None, false, window, cx);
                    cx.notify();
                })
                .ok();
        })
    }
}

impl PickerDelegate for LspFormFieldDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "lsp form"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        if self.field.description.is_empty() {
            return "Enter a value".into();
        }
        self.field.description.as_str().into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        match self.field.field_type {
            FormFieldType::Enum { .. } => Some("No matches".into()),
            FormFieldType::File { existence, .. } => {
                if self.query.is_empty() || existence.is_some_and(|e| e == FileExistence::NEW) {
                    Some("Type a path…".into())
                } else {
                    Some("No matches".into())
                }
            }
            _ => None,
        }
    }

    fn match_count(&self) -> usize {
        if matches!(self.field.field_type, FormFieldType::File { .. }) {
            self.path_matches.len()
        } else {
            self.matches.len()
        }
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<picker::Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn confirm(
        &mut self,
        _secondary: bool,
        window: &mut Window,
        cx: &mut Context<picker::Picker<Self>>,
    ) {
        let value = match &self.field.field_type {
            FormFieldType::String | FormFieldType::Unsupported => {
                if !self.field.required && self.query.trim().is_empty() {
                    Value::Null
                } else {
                    Value::String(self.query.clone())
                }
            }
            FormFieldType::Bool => {
                let Some(selected) = self.matches.get(self.selected_index) else {
                    return;
                };
                Value::Bool(selected.string == "Yes")
            }
            FormFieldType::Number => {
                if !self.field.required && self.query.trim().is_empty() {
                    Value::Null
                } else {
                    let Ok(number) = self.query.trim().parse() else {
                        self.error = Some("Enter valid number".into());
                        cx.notify();
                        return;
                    };
                    Value::Number(number)
                }
            }
            FormFieldType::Enum { .. } | FormFieldType::LazyEnum { .. } => {
                let Some(selected) = self.matches.get(self.selected_index) else {
                    return;
                };
                Value::String(selected.string.clone())
            }
            FormFieldType::File { existence, .. } => {
                let query = self.query.trim();
                let existence = existence.unwrap_or(FileExistence::NEW | FileExistence::EXISTING);

                let path = if existence.allows(FileExistence::EXISTING)
                    && let Some(selected) = self.path_matches.get(self.selected_index)
                {
                    self.project
                        .read(cx)
                        .worktree_for_id(WorktreeId::from_usize(selected.worktree_id), cx)
                        .map(|wt| wt.read(cx).abs_path().join(selected.path.as_std_path()))
                } else if existence.allows(FileExistence::NEW) && !query.is_empty() {
                    let path = Path::new(query);
                    if path.is_absolute() {
                        Some(path.to_path_buf())
                    } else {
                        self.project
                            .read(cx)
                            .worktrees(cx)
                            .find(|worktree| !worktree.read(cx).is_single_file())
                            .map(|wt| wt.read(cx).abs_path().join(path))
                    }
                } else {
                    None
                };

                match path.and_then(|path| lsp::Uri::from_file_path(path).ok()) {
                    Some(uri) => Value::String(uri.to_string()),
                    None if !self.field.required && query.is_empty() => Value::Null,
                    None => {
                        self.error = Some("Enter a valid path".into());
                        cx.notify();
                        return;
                    }
                }
            }
        };
        self.form
            .update(cx, |form, cx| {
                form.advance(
                    FormAnswer {
                        id: self.field.id.clone(),
                        value,
                    },
                    window,
                    cx,
                );
            })
            .ok();
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<picker::Picker<Self>>) {
        self.form
            .update(cx, |form, cx| {
                if form.current_picker == self.field_index {
                    cx.emit(DismissEvent)
                }
            })
            .ok();
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<picker::Picker<Self>>,
    ) -> gpui::Task<()> {
        self.error = None;
        match &self.field.field_type {
            FormFieldType::String | FormFieldType::Number | FormFieldType::Unsupported => {
                self.query = query;
                Task::ready(())
            }
            FormFieldType::Bool => {
                let candidates: Arc<Vec<StringMatchCandidate>> = Arc::new(vec![
                    StringMatchCandidate::new(0, "Yes"),
                    StringMatchCandidate::new(1, "No"),
                ]);
                self.update_matches_with_candidates(query, candidates, window, cx)
            }
            FormFieldType::Enum { name: _, entries } => {
                self.entries = entries.clone();
                let candidates = Arc::new(
                    entries
                        .iter()
                        .enumerate()
                        .map(|(i, entry)| StringMatchCandidate::new(i, &entry.value))
                        .collect(),
                );

                self.update_matches_with_candidates(query, candidates, window, cx)
            }
            FormFieldType::LazyEnum { source, config } => {
                let request = self.server.request::<ListEnum>(
                    ListEnumParams {
                        source: source.clone(),
                        config: config.clone(),
                        query: query,
                    },
                    self.request_timeout,
                );
                cx.spawn_in(window, async move |picker, cx| {
                    let entries: Vec<FormEnumEntry> = match request.await.into_response() {
                        Ok(entries) => entries,
                        Err(err) => {
                            picker
                                .update_in(cx, |picker, _, cx| {
                                    picker.delegate.entries.clear();
                                    picker.delegate.matches.clear();
                                    picker.delegate.error = Some(err.to_string());
                                    cx.notify();
                                })
                                .ok();
                            return;
                        }
                    };

                    picker
                        .update_in(cx, |picker, window, cx| {
                            picker.delegate.entries = entries.clone();
                            picker.delegate.matches = entries
                                .iter()
                                .enumerate()
                                .map(|(index, entry)| StringMatch {
                                    candidate_id: index,
                                    string: entry.value.clone(),
                                    positions: Vec::new(),
                                    score: 0.0,
                                })
                                .collect();
                            picker.set_selected_index(0, None, false, window, cx);
                            cx.notify();
                        })
                        .ok();
                })
            }
            FormFieldType::File {
                existence,
                file_type,
                filters,
            } => {
                self.query = query.clone();

                if existence.is_some_and(|e| e == FileExistence::NEW) {
                    return Task::ready(());
                }

                let candidates = match file_type {
                    None | Some(FileType::REGULAR) => Candidates::Files,
                    Some(FileType::DIRECTORY) => Candidates::Directories,
                    _ => Candidates::Entries,
                };

                let filters = filters.clone();
                let candidate_sets: Vec<PathMatchCandidateSet> = self
                    .project
                    .read(cx)
                    .worktrees(cx)
                    .map(|worktree| {
                        let worktree = worktree.read(cx);
                        PathMatchCandidateSet {
                            snapshot: worktree.snapshot(),
                            include_ignored: worktree
                                .root_entry()
                                .is_some_and(|entry| entry.is_ignored),
                            include_root_name: false,
                            candidates,
                        }
                    })
                    .collect();

                cx.spawn_in(window, async move |picker, cx| {
                    let mut matches = match_path_sets(
                        candidate_sets,
                        &query,
                        &None,
                        PathMatchOptions {
                            max_results: MaxResults::limit::<100>(),
                            ..Default::default()
                        },
                        cx.background_executor().clone(),
                    )
                    .await;

                    if let Some(filters) = filters
                        && !filters.is_empty()
                    {
                        matches.retain(|m| {
                            m.is_dir
                                || m.path.extension().is_some_and(|extension| {
                                    filters.iter().any(|filter| extension == filter)
                                })
                        });
                    }

                    picker
                        .update_in(cx, |picker, window, cx| {
                            picker.delegate.path_matches = matches;
                            picker.set_selected_index(0, None, false, window, cx);
                            cx.notify();
                        })
                        .ok();
                })
            }
        }
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<picker::Picker<Self>>,
    ) -> Option<Self::ListItem> {
        if matches!(self.field.field_type, FormFieldType::File { .. }) {
            let path_match = self.path_matches.get(ix)?;
            let full_path = path_match.path_prefix.join(&path_match.path);
            return Some(
                ListItem::new(ix)
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .child(HighlightedLabel::new(
                        full_path.as_unix_str().to_string(),
                        path_match.positions.clone(),
                    )),
            );
        }

        let m = self.matches.get(ix)?;
        let entry = self.entries.get(m.candidate_id);

        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .gap_2()
                        .child(HighlightedLabel::new(m.string.clone(), m.positions.clone()))
                        .when_some(entry, |this, entry| {
                            this.child(
                                Label::new(entry.description.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        }),
                ),
        )
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        if matches!(
            self.field.field_type,
            FormFieldType::Enum { .. } | FormFieldType::LazyEnum { .. }
        ) {
            return None;
        }

        Some(
            v_flex()
                .w_full()
                .when_some(
                    self.field.error.clone().or(self.error.clone()),
                    |this, error| {
                        this.child(
                            h_flex().px_3().pt_2().w_full().gap_1p5().child(
                                Label::new(error).size(LabelSize::Small).color(Color::Error),
                            ),
                        )
                    },
                )
                .child(h_flex().px_3().pt_2().pb_1().w_full().gap_1p5().child(
                    Headline::new(self.field.description.clone()).size(HeadlineSize::XSmall),
                ))
                .into_any_element(),
        )
    }
}
