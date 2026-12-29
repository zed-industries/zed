//! Shows what a study becomes, and creates it: code, a circuit, a mechanism,
//! or a solid part.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, anyhow, ensure};
use engineering_engine::{copy_new, solidcraft::create_part};
use engineering_workbench::{
    Applied, Design, FieldEditor, LiveCanvas as _, applied_line, editable_value,
};
use gpui::{Entity, Task, Window};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::prelude::*;
use workspace::WorkbenchKind;

use crate::{Export, Study, StudyCanvas, TransferDesign};

/// What the engine made of the study.
#[derive(Debug, Deserialize)]
pub struct Made {
    #[serde(default)]
    files: Vec<MadeFile>,
    /// Builds a solid part instead of files.
    #[serde(default)]
    commands: Vec<Value>,
    notes: Vec<SharedString>,
    options: Vec<MadeOption>,
}

#[derive(Debug, Deserialize)]
struct MadeFile {
    name: String,
    text: String,
}

#[derive(Clone, Debug, Deserialize)]
struct MadeOption {
    id: String,
    name: SharedString,
    text: SharedString,
}

#[derive(Default)]
pub struct Preview {
    /// What a controller is built from. Wings and propellers have no choice.
    pub format: Option<SharedString>,
    /// Whether it becomes the other kind of study.
    pub is_transfer: bool,
    /// Only what a person typed.
    typed: BTreeMap<String, String>,
    /// Nothing while the engine works on it.
    pub made: Option<Result<Arc<Made>, SharedString>>,
    editing: Option<FieldEditor>,
    is_creating: bool,
    /// Counts requests, so that a late answer to an older one is dropped.
    request: usize,
}

impl Preview {
    pub fn is_typing(&self) -> bool {
        self.editing.is_some()
    }

    fn command<S: Study>(&self) -> &'static str {
        if self.is_transfer {
            "transfer"
        } else {
            S::EXPORT_COMMAND
        }
    }

    fn options(&self) -> Vec<MadeOption> {
        match &self.made {
            Some(Ok(made)) => made.options.clone(),
            _ => Vec::new(),
        }
    }

    fn arguments(&self, name: &str) -> Value {
        json!({ "id": self.format, "name": name, "options": self.typed })
    }
}

/// Writes all files, or none if a name is taken.
fn write_files(files: &[MadeFile], folder: &std::path::Path) -> Result<Vec<PathBuf>> {
    let paths: Vec<_> = files.iter().map(|file| folder.join(&file.name)).collect();
    for path in &paths {
        ensure!(!path.exists(), "{} already exists.", path.display());
    }
    let draft = tempfile::tempdir()?;
    for (file, path) in files.iter().zip(&paths) {
        let whole = draft.path().join("whole");
        std::fs::write(&whole, &file.text)?;
        copy_new(&whole, path)?;
    }
    Ok(paths)
}

impl<S: Study> StudyCanvas<S> {
    pub(crate) fn toggle_export(&mut self, _: &Export, _: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        let last = self.preview.take();
        if last.is_none_or(|preview| preview.is_transfer) {
            let frame = self.live().frame.as_ref();
            let format = frame.and_then(|frame| {
                let mut formats = frame.formats().iter();
                formats.find(|format| format.problem.is_none())
            });
            self.preview = Some(Preview {
                format: format.map(|format| format.id.clone()),
                ..Preview::default()
            });
            self.refresh_export(cx);
        }
        cx.notify();
    }

    pub(crate) fn toggle_transfer(
        &mut self,
        _: &TransferDesign,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if S::TRANSFER.is_none() {
            return;
        }
        let last = self.preview.take();
        if last.is_none_or(|preview| !preview.is_transfer) {
            self.preview = Some(Preview {
                is_transfer: true,
                ..Preview::default()
            });
            self.refresh_export(cx);
        }
        cx.notify();
    }

    pub(crate) fn choose_format(&mut self, format: SharedString, cx: &mut Context<Self>) {
        self.commit_option(cx);
        if let Some(preview) = &mut self.preview
            && !preview.is_creating
        {
            preview.format = Some(format);
            // Other parts have other options.
            preview.typed.clear();
            preview.made = None;
            self.refresh_export(cx);
        }
    }

    /// Asks again what would be created, after something changed.
    pub(crate) fn refresh_export(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let name = self.file_name(cx);
        let Some(preview) = self.preview.as_mut().filter(|preview| !preview.is_creating) else {
            return;
        };
        preview.request += 1;
        let (request, arguments) = (preview.request, preview.arguments(&name));
        let command = preview.command::<S>();
        let made = session.update(cx, |session, cx| {
            session.query_as::<Made>(command, arguments, cx)
        });
        cx.spawn(async move |this, cx| {
            let made = made.await;
            let shown = this.update(cx, |this, cx| {
                let preview = this.preview.as_mut();
                if let Some(preview) = preview.filter(|preview| preview.request == request) {
                    let made = made.map(Arc::new);
                    preview.made =
                        Some(made.map_err(|error| error.root_cause().to_string().into()));
                    cx.notify();
                }
            });
            if let Err(error) = shown {
                log::debug!("the study closed before its export was shown: {error}");
            }
        })
        .detach();
    }

    fn file_name(&self, cx: &App) -> String {
        let path = self.live().design.read(cx).abs_path();
        let name = path.file_stem().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    fn edit_option(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_option(cx);
        if let Some(preview) = &mut self.preview
            && !preview.is_creating
            && let Some(option) = preview.options().get(index)
        {
            let text = option.text.to_string();
            preview.editing = Some(FieldEditor::open(
                index,
                text,
                window,
                cx,
                Self::commit_option,
            ));
            cx.notify();
        }
    }

    fn commit_option(&mut self, cx: &mut Context<Self>) {
        let Some(preview) = &mut self.preview else {
            return;
        };
        let Some(editor) = preview.editing.take() else {
            return;
        };
        let text = editor.text(cx);
        let options = preview.options();
        if let Some(option) = options.get(editor.index)
            && option.text != text
        {
            preview.typed.insert(option.id.clone(), text);
            self.refresh_export(cx);
        }
        cx.notify();
    }

    fn cancel_option(&mut self, cx: &mut Context<Self>) {
        if let Some(preview) = &mut self.preview {
            preview.editing = None;
        }
        cx.notify();
    }

    fn render_formats(
        &self,
        preview: &Preview,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<S>> {
        let frame = self.live().frame.as_ref()?;
        let formats = frame.formats();
        if formats.is_empty() {
            return None;
        }
        let rows = formats.iter().enumerate().map(|(index, format)| {
            let is_chosen = preview.format.as_ref() == Some(&format.id);
            let id = format.id.clone();
            let button = Button::new(("export-format", index), format.name.clone())
                .label_size(LabelSize::Small)
                .toggle_state(is_chosen)
                .disabled(format.problem.is_some())
                .on_click(cx.listener(move |this, _, _, cx| this.choose_format(id.clone(), cx)));
            v_flex()
                .debug_selector(|| format!("export-{}", format.id))
                .child(h_flex().child(button))
                .children(
                    format
                        .problem
                        .clone()
                        .map(|problem| div().pl_2().child(small(problem).color(Color::Muted))),
                )
        });
        Some(v_flex().w_full().gap_0p5().children(rows))
    }

    pub(crate) fn render_export(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let preview = self.preview.as_ref()?;
        let mut list = v_flex()
            .w_full()
            .gap_1()
            .children(self.render_formats(preview, cx));
        let made = match &preview.made {
            Some(Ok(made)) => Some(made),
            Some(Err(problem)) => {
                list = list.child(small(problem.clone()).color(Color::Error));
                if !preview.typed.is_empty() {
                    list = list.child(
                        Button::new("reset-options", "Use the Suggested Values")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(preview) = &mut this.preview {
                                    preview.typed.clear();
                                }
                                this.refresh_export(cx);
                            })),
                    );
                }
                None
            }
            None => {
                list = list.child(small("Working it out…").color(Color::Muted));
                None
            }
        };
        if let Some(made) = made {
            for (index, option) in made.options.iter().enumerate() {
                let editing = preview.editing.as_ref();
                let field = match editing.filter(|editor| editor.index == index) {
                    Some(editor) => editor.render(cx, Self::commit_option, Self::cancel_option),
                    None => {
                        editable_value(("export-option", index), small(option.text.clone()), cx)
                            .debug_selector(|| format!("export-option-{}", option.id))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_option(index, window, cx)
                            }))
                            .into_any_element()
                    }
                };
                list = list.child(applied_line(option.name.clone(), field));
            }
            if !made.files.is_empty() {
                let names: Vec<_> = made.files.iter().map(|file| file.name.as_str()).collect();
                let names = small(names.join(", ")).color(Color::Muted);
                list = list.child(applied_line("New files".into(), names));
            }
            for note in &made.notes {
                list = list.child(small(note.clone()).color(Color::Muted));
            }
        }
        Some(self.render_apply_card(list, preview.is_creating, made.is_some(), cx))
    }
}

impl<S: Study> Applied for StudyCanvas<S> {
    const TITLE: &'static str = S::EXPORT_LABEL;
    const NOTE: &'static str = S::EXPORT_NOTE;
    const CREATE: &'static str = S::EXPORT_BUTTON;

    fn wording(&self) -> [&'static str; 3] {
        let is_transfer = self.preview.as_ref().is_some_and(|it| it.is_transfer);
        match S::TRANSFER.filter(|_| is_transfer) {
            Some(transfer) => [transfer.label, transfer.note, "Create File…"],
            None => [Self::TITLE, Self::NOTE, Self::CREATE],
        }
    }

    fn kind(&self) -> WorkbenchKind {
        let is_transfer = self.preview.as_ref().is_some_and(|it| it.is_transfer);
        if let Some(transfer) = S::TRANSFER.filter(|_| is_transfer) {
            return transfer.kind;
        }
        let format = self.preview.as_ref().and_then(|it| it.format.as_deref());
        match format {
            Some("circuit") => WorkbenchKind::ElectronicsSimulation,
            Some("mechanism") => WorkbenchKind::MechanismSimulation,
            Some(_) => WorkbenchKind::Programming,
            None => WorkbenchKind::MechanicalCad,
        }
    }

    fn design(&self) -> &Entity<Design> {
        &self.live().design
    }

    fn create_at(&mut self, path: PathBuf, cx: &mut Context<Self>) -> Task<Result<Vec<PathBuf>>> {
        self.commit_option(cx);
        let session = self.session(cx);
        let (Some(session), Some(preview)) = (session, self.preview.as_mut()) else {
            return Task::ready(Err(anyhow!("There is nothing to create.")));
        };
        preview.is_creating = true;
        cx.notify();
        // The names inside the files follow the name that was chosen last.
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let arguments = preview.arguments(&name);
        let command = preview.command::<S>();
        let made = session.update(cx, |session, cx| {
            session.query_as::<Made>(command, arguments, cx)
        });
        let executor = cx.background_executor().clone();
        let created = cx.background_spawn(async move {
            let made = made.await?;
            if made.commands.is_empty() {
                let folder = path.parent().context("the files need a folder")?;
                write_files(&made.files, folder)
            } else {
                let file = path.with_extension("sc");
                create_part(made.commands, false, &file, &executor).await?;
                Ok(vec![file])
            }
        });
        cx.spawn(async move |this, cx| {
            let created = created.await;
            this.update(cx, |this, cx| {
                if created.is_ok() {
                    this.preview = None;
                } else if let Some(preview) = &mut this.preview {
                    preview.is_creating = false;
                }
                cx.notify();
            })?;
            created
        })
    }

    fn close_preview(&mut self, cx: &mut Context<Self>) {
        self.preview = None;
        cx.notify();
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}
