use futures::channel::oneshot;
use gpui::{DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ScrollHandle};
use project::mcp_registry_store::{RegistryInput, RegistryInputKind, RegistryInputValues};
use ui::{Modal, ModalFooter, ModalHeader, Section, prelude::*};
use ui_input::InputField;
use workspace::{ModalView, Workspace};

pub(super) fn prompt(
    title: String,
    warning: String,
    action: &'static str,
    inputs: Vec<RegistryInput>,
    window: &mut Window,
    cx: &mut App,
) -> oneshot::Receiver<RegistryInputValues> {
    let (sender, receiver) = oneshot::channel();
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return receiver;
    };
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            let fields = inputs
                .into_iter()
                .map(|input| {
                    let kind = match input.kind {
                        RegistryInputKind::Header => "HTTP header",
                        RegistryInputKind::Environment => "Environment variable",
                        RegistryInputKind::BundleSetting => "Bundle setting",
                        RegistryInputKind::NamedArgument
                        | RegistryInputKind::PositionalArgument => "Argument",
                    };
                    let fixed = input.value.is_some();
                    let required = if fixed {
                        " (fixed)"
                    } else if input.required {
                        " (required)"
                    } else {
                        ""
                    };
                    let secret = if input.secret { " (secret)" } else { "" };
                    let label = format!("{kind}: {}{required}{secret}", input.name);
                    let field = cx.new(|cx| {
                        let mut field =
                            InputField::new(window, cx, input.placeholder.as_deref().unwrap_or(""))
                                .label(label)
                                .tab_index(0)
                                .tab_stop(!fixed);
                        if input.secret {
                            field = field.masked(true);
                        }
                        if let Some(value) = input.value.as_ref().or(input.default.as_ref()) {
                            field.set_text(value, window, cx);
                        }
                        field.editor().set_read_only(fixed, cx);
                        field
                    });
                    (input, field)
                })
                .collect();
            RegistryInputModal {
                title: title.into(),
                warning: warning.into(),
                action,
                fields,
                sender: Some(sender),
                scroll: ScrollHandle::new(),
            }
        });
    });
    receiver
}

struct RegistryInputModal {
    title: SharedString,
    warning: SharedString,
    action: &'static str,
    fields: Vec<(RegistryInput, Entity<InputField>)>,
    sender: Option<oneshot::Sender<RegistryInputValues>>,
    scroll: ScrollHandle,
}

impl ModalView for RegistryInputModal {}
impl EventEmitter<DismissEvent> for RegistryInputModal {}

impl Focusable for RegistryInputModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let (_, field) = self
            .fields
            .iter()
            .find(|(input, _)| input.value.is_none())
            .or_else(|| self.fields.first())
            .expect("only shown for servers with inputs");
        field.focus_handle(cx)
    }
}

impl RegistryInputModal {
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut values = RegistryInputValues::default();
        let mut invalid = None;
        for (input, field) in &self.fields {
            let error = values.add(input, field.read(cx).text(cx)).err();
            if error.is_some() && invalid.is_none() {
                invalid = Some(field.focus_handle(cx));
            }
            field.update(cx, |field, cx| {
                field.set_error(error.map(|e| e.to_string()), cx)
            });
        }
        if let Some(focus) = invalid {
            focus.focus(window, cx);
            return;
        }
        if let Some(sender) = self.sender.take() {
            _ = sender.send(values);
        }
        cx.emit(DismissEvent);
    }
}

impl Render for RegistryInputModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut form = v_flex()
            .gap_3()
            .child(Label::new(self.warning.clone()))
            .child(
                Label::new("Only fields marked secret use the credential store. Other values are saved in settings.json.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        for (input, field) in &self.fields {
            form = form.child(
                v_flex()
                    .gap_1()
                    .child(field.clone())
                    .when_some(input.description.clone(), |this, description| {
                        this.child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(!input.choices.is_empty(), |this| {
                        this.child(
                            Label::new(format!("Choices: {}", input.choices.join(", ")))
                                .size(LabelSize::Small),
                        )
                    }),
            );
        }
        let buttons = h_flex()
            .gap_2()
            .child(
                Button::new("cancel", "Cancel")
                    .tab_index(0isize)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            )
            .child(
                Button::new("install", self.action)
                    .tab_index(0isize)
                    .style(ButtonStyle::Filled)
                    .aria_description(self.warning.clone())
                    .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
            );
        div()
            .elevation_3(cx)
            .w(rems(36.))
            .max_h(vh(0.75, window))
            .key_context("ConfigureContextServerModal")
            .tab_group()
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.confirm(window, cx)
                }),
            )
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(window, cx)))
            .child(
                Modal::new("mcp-registry-inputs", Some(self.scroll.clone()))
                    .header(ModalHeader::new().headline(self.title.clone()))
                    .section(Section::new().child(form))
                    .footer(ModalFooter::new().end_slot(buttons)),
            )
    }
}
