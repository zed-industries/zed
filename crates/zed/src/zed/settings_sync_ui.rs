use std::collections::BTreeMap;
use std::mem::{self, Discriminant};
use std::sync::Arc;

use anyhow::Result;
use command_palette_hooks::CommandPaletteFilter;
use editor::Editor;
use feature_flags::{FeatureFlagAppExt as _, FeatureFlagViewExt as _, SettingsSyncFeatureFlag};
use gpui::{
    Action as _, App, AppContext as _, ClickEvent, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, Point, PromptLevel, ScrollHandle, Subscription, Task, WeakEntity,
    Window,
};
use settings_sync::{
    Change, EraseScope, FirstSyncChoice, FirstSyncPreview, ListSyncedSettingsHistoryResponse,
    PendingDecision, SettingsSyncEngine, SettingsSyncEvent, StopReason, SyncConflict, SyncStatus,
    SyncedSettingsGroupTarget, SyncedSettingsHost,
};
use time::{OffsetDateTime, UtcOffset};
use time_format::TimestampFormat;
use ui::{
    Modal, ModalHeader, Section, SectionHeader, ToggleButtonGroup, ToggleButtonGroupStyle,
    ToggleButtonSimple, Tooltip, WithScrollbar, prelude::*,
};
use workspace::notifications::simple_message_notification::MessageNotification;
use workspace::notifications::{
    NotificationId, NotifyTaskExt as _, dismiss_app_notification, show_app_notification,
};
use workspace::{DismissDecision, ModalView, MultiWorkspace, Workspace};
use zed_actions::settings_sync::OpenStatus;

const ACTION_NAMESPACE: &str = "settings_sync";
const PRIVACY_POLICY_URL: &str = "https://zed.dev/privacy-policy";
const MAX_VALUE_CHARS: usize = 80;

struct StatusNotification;
struct ConflictsNotification;

pub fn init(cx: &mut App) {
    let Some(engine) = settings_sync::engine(cx) else {
        return;
    };

    if !cx.has_flag::<SettingsSyncFeatureFlag>() {
        CommandPaletteFilter::update_global(cx, |filter, _| {
            filter.hide_namespace(ACTION_NAMESPACE)
        });
    }
    cx.observe_flag::<SettingsSyncFeatureFlag, _>(|is_enabled, cx| {
        CommandPaletteFilter::update_global(cx, |filter, _| {
            if *is_enabled {
                filter.show_namespace(ACTION_NAMESPACE);
            } else {
                filter.hide_namespace(ACTION_NAMESPACE);
            }
        });
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenStatus, window, cx| {
            if !cx.has_flag::<SettingsSyncFeatureFlag>()
                || workspace.active_modal::<SettingsSyncModal>(cx).is_some()
            {
                return;
            }
            let Some(engine) = settings_sync::engine(cx) else {
                return;
            };
            let workspace_handle = cx.entity().downgrade();
            workspace.toggle_modal(window, cx, |window, cx| {
                SettingsSyncModal::new(engine, workspace_handle, window, cx)
            });
        });
    })
    .detach();

    cx.observe(&engine, {
        let mut notices = Notices::default();
        move |engine, cx| notices.update(&engine, cx)
    })
    .detach();
}

/// What the notifications have told the user already.
#[derive(Default)]
struct Notices {
    /// The last status notice that was shown, or that an open modal stood for.
    status: Option<(NoticeKind, SharedString)>,
    /// The conflicts that had a notification or were listed in an open modal.
    seen_conflicts: Vec<SyncConflict>,
    /// The conflicts that the notification on screen names.
    shown_conflicts: Vec<SyncConflict>,
}

impl Notices {
    fn update(&mut self, engine: &Entity<SettingsSyncEngine>, cx: &mut App) {
        let is_modal_open = is_modal_open(cx);
        self.update_conflicts(engine, is_modal_open, cx);

        let status = engine.read(cx).status().clone();
        let is_between_states = matches!(status, SyncStatus::Syncing | SyncStatus::Failed(_));
        let notice = status_notice(&status, engine.read(cx).pending_decision());
        let key = notice
            .as_ref()
            .map(|notice| (notice.kind, notice.message.clone()));
        let id = NotificationId::unique::<StatusNotification>();
        // An answered question is not a pending one. What its Apply ends in is news, also
        // when that is the question that was seen before.
        if engine.read(cx).is_first_sync_approved() {
            self.status = None;
            dismiss_app_notification(&id, cx);
            return;
        }
        if is_modal_open {
            dismiss_app_notification(&id, cx);
            if !is_between_states {
                self.status = key;
            }
            return;
        }
        if is_between_states || self.status == key {
            return;
        }
        self.status = key;
        dismiss_app_notification(&id, cx);
        if let Some(notice) = notice {
            show_app_notification(id, cx, move |cx| {
                let notice = notice.clone();
                cx.new(|cx| {
                    MessageNotification::new(notice.message, cx)
                        .primary_message(notice.button)
                        .primary_on_click(move |window, cx| {
                            window.dispatch_action(notice.action.boxed_clone(), cx);
                        })
                })
            });
        }
    }

    fn update_conflicts(
        &mut self,
        engine: &Entity<SettingsSyncEngine>,
        is_modal_open: bool,
        cx: &mut App,
    ) {
        let conflicts = engine.read(cx).conflicts().to_vec();
        let id = NotificationId::unique::<ConflictsNotification>();
        self.seen_conflicts.retain(|seen| conflicts.contains(seen));
        let is_shown_settled = self
            .shown_conflicts
            .iter()
            .any(|shown| !self.seen_conflicts.contains(shown));
        if is_modal_open || is_shown_settled {
            dismiss_app_notification(&id, cx);
            self.shown_conflicts.clear();
        }
        let fresh = conflicts
            .into_iter()
            .filter(|conflict| !self.seen_conflicts.contains(conflict))
            .collect::<Vec<_>>();
        self.seen_conflicts.extend(fresh.iter().cloned());
        if is_modal_open || fresh.is_empty() {
            return;
        }
        self.shown_conflicts = fresh.clone();
        let (message, button) = match fresh.as_slice() {
            [conflict] => (
                format!("Settings sync kept {}.", describe_conflict(conflict)),
                "Use Mine",
            ),
            conflicts => (
                format!(
                    "Settings sync kept {} settings of other devices over yours.",
                    conflicts.len()
                ),
                "Review",
            ),
        };
        dismiss_app_notification(&id, cx);
        let engine = engine.downgrade();
        show_app_notification(id, cx, move |cx| {
            let (engine, fresh, message) = (engine.clone(), fresh.clone(), message.clone());
            let workspace = cx.entity().downgrade();
            cx.new(|cx| {
                MessageNotification::new(message, cx)
                    .primary_message(button)
                    .primary_on_click(move |window, cx| match fresh.as_slice() {
                        [conflict] => {
                            let reverted = engine.update(cx, |engine, cx| {
                                engine.revert_conflict(conflict.clone(), cx)
                            });
                            if let Ok(reverted) = reverted {
                                reverted.detach_and_notify_err(workspace.clone(), window, cx);
                            }
                        }
                        _ => window.dispatch_action(OpenStatus.boxed_clone(), cx),
                    })
            })
        });
    }
}

#[derive(Clone)]
struct StatusNotice {
    kind: NoticeKind,
    message: SharedString,
    button: &'static str,
    action: NoticeAction,
}

#[derive(Clone, Copy, PartialEq)]
enum NoticeKind {
    Decision(Option<Discriminant<PendingDecision>>),
    Stopped(Discriminant<StopReason>),
}

#[derive(Clone, Copy, PartialEq)]
enum NoticeAction {
    OpenStatus,
    OpenSettingsFile,
    CheckForUpdates,
}

impl NoticeAction {
    fn boxed_clone(self) -> Box<dyn gpui::Action> {
        match self {
            Self::OpenStatus => OpenStatus.boxed_clone(),
            Self::OpenSettingsFile => zed_actions::OpenSettingsFile.boxed_clone(),
            Self::CheckForUpdates => auto_update::Check.boxed_clone(),
        }
    }
}

fn status_notice(status: &SyncStatus, decision: Option<&PendingDecision>) -> Option<StatusNotice> {
    let (kind, message, button, action) = match status {
        SyncStatus::WaitingForDecision => (
            NoticeKind::Decision(decision.map(mem::discriminant)),
            SharedString::from("Settings sync is waiting for your choice."),
            "Review",
            NoticeAction::OpenStatus,
        ),
        // Zed says by itself that it cannot read the settings file.
        SyncStatus::Stopped(StopReason::UnreadableSettings(_)) => return None,
        SyncStatus::Stopped(reason) => {
            let (button, action) = stop_action(reason);
            let message = format!("Settings sync is paused: {}.", stop_reason_text(reason));
            (
                NoticeKind::Stopped(mem::discriminant(reason)),
                message.into(),
                button,
                action,
            )
        }
        SyncStatus::Off
        | SyncStatus::SignedOut
        | SyncStatus::Unavailable
        | SyncStatus::Syncing
        | SyncStatus::Synced
        | SyncStatus::Failed(_) => return None,
    };
    Some(StatusNotice {
        kind,
        message,
        button,
        action,
    })
}

fn stop_action(reason: &StopReason) -> (&'static str, NoticeAction) {
    match reason {
        StopReason::UpdateRequired => ("Check for Updates", NoticeAction::CheckForUpdates),
        StopReason::MigrationRequired
        | StopReason::UnreadableSettings(_)
        | StopReason::InvalidSettings(_)
        | StopReason::TooLarge => ("Open Settings", NoticeAction::OpenSettingsFile),
        StopReason::Contended | StopReason::Rejected(_) => {
            ("Open Status", NoticeAction::OpenStatus)
        }
    }
}

fn stop_reason_text(reason: &StopReason) -> String {
    match reason {
        StopReason::UpdateRequired => String::from(
            "a newer version of Zed wrote the synced settings or this settings file, \
             sync continues after this Zed is updated",
        ),
        StopReason::MigrationRequired => String::from(
            "the settings file holds deprecated settings, update the file to sync again",
        ),
        StopReason::UnreadableSettings(problem) => {
            format!("Zed cannot read the settings file ({problem})")
        }
        StopReason::InvalidSettings(problem) => problem.trim_end_matches('.').to_string(),
        StopReason::TooLarge => String::from("the settings are too large to sync"),
        StopReason::Contended => String::from(
            "other devices kept changing the synced settings, sync continues with the next change",
        ),
        StopReason::Rejected(message) => message.trim_end_matches('.').to_string(),
    }
}

fn status_text(status: &SyncStatus) -> String {
    match status {
        SyncStatus::Off => String::from("Off"),
        SyncStatus::SignedOut => String::from("Sign in to sync your settings"),
        SyncStatus::Unavailable => String::from("Not available for this account"),
        SyncStatus::WaitingForDecision => String::from("Waiting for your choice"),
        SyncStatus::Syncing => String::from("Syncing…"),
        SyncStatus::Synced => String::from("On"),
        SyncStatus::Stopped(reason) => format!("Paused: {}", stop_reason_text(reason)),
        SyncStatus::Failed(error) => format!("Failed, trying again: {error}"),
    }
}

fn describe_conflict(conflict: &SyncConflict) -> String {
    let path = &conflict.conflict.path;
    let device = match &conflict.changed_by {
        Some(label) => format!("from {label}"),
        None => String::from("from another device"),
    };
    let kept = match &conflict.conflict.remote {
        Some(value) => format!("{path} = {} {device}", format_value(value)),
        None => format!("the removal of {path} {device}"),
    };
    match &conflict.conflict.local {
        Some(value) => format!("{kept}; yours was {}", format_value(value)),
        None => format!("{kept}; you had removed it"),
    }
}

fn format_value(value: &serde_json::Value) -> String {
    util::truncate_and_trailoff(&value.to_string(), MAX_VALUE_CHARS)
}

fn describe_change(change: &Change) -> String {
    let path = &change.path;
    match (&change.before, &change.after) {
        (Some(before), Some(after)) => format!(
            "change {path} from {} to {}",
            format_value(before),
            format_value(after)
        ),
        (None, Some(after)) => format!("add {path} = {}", format_value(after)),
        (Some(before), None) => format!("remove {path}, now {}", format_value(before)),
        (None, None) => format!("remove {path}"),
    }
}

fn format_time(timestamp: OffsetDateTime) -> String {
    time_format::format_localized_timestamp(
        timestamp,
        OffsetDateTime::now_utc(),
        UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        TimestampFormat::EnhancedAbsolute,
    )
}

fn format_unix_time(seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(seconds)
        .map(format_time)
        .unwrap_or_default()
}

fn hosts_by_group(hosts: &[SyncedSettingsHost]) -> BTreeMap<&str, Vec<&SyncedSettingsHost>> {
    let mut groups = BTreeMap::<&str, Vec<&SyncedSettingsHost>>::new();
    for host in hosts {
        groups.entry(host.group_id.as_str()).or_default().push(host);
    }
    groups
}

fn group_label(hosts: &[&SyncedSettingsHost]) -> String {
    hosts
        .iter()
        .map(|host| host.label.as_str())
        .collect::<Vec<_>>()
        .join(" + ")
}

fn action_row(text: String, color: Color, button: Button) -> impl IntoElement {
    h_flex()
        .gap_2()
        .items_start()
        .justify_between()
        .child(
            div()
                .min_w_0()
                .flex_1()
                .child(Label::new(text).size(LabelSize::Small).color(color)),
        )
        .child(div().flex_none().child(button))
}

fn is_modal_open(cx: &App) -> bool {
    cx.windows().into_iter().any(|window| {
        window
            .downcast::<MultiWorkspace>()
            .and_then(|multi_workspace| {
                multi_workspace
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace.workspaces().into_iter().any(|workspace| {
                            workspace
                                .read(cx)
                                .active_modal::<SettingsSyncModal>(cx)
                                .is_some()
                        })
                    })
                    .ok()
            })
            .unwrap_or(false)
    })
}

struct SettingsSyncModal {
    engine: Entity<SettingsSyncEngine>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    label_editor: Entity<Editor>,
    shown_own_label: Option<String>,
    hosts: Vec<SyncedSettingsHost>,
    history: Option<ListSyncedSettingsHistoryResponse>,
    /// The account and the cloud version that the lists were loaded for.
    loaded_for: Option<(Option<u32>, Option<u64>)>,
    load_error: Option<SharedString>,
    operation_error: Option<SharedString>,
    is_running: bool,
    _load: Task<()>,
    _join: Task<()>,
    _confirmation: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for SettingsSyncModal {}

impl ModalView for SettingsSyncModal {
    /// Closing the consent without an answer is the answer "no", as the Cancel button is.
    fn on_before_dismiss(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        let is_consent_asked = matches!(
            self.engine.read(cx).pending_decision(),
            Some(PendingDecision::Consent { .. })
        );
        if is_consent_asked && cx.has_flag::<SettingsSyncFeatureFlag>() {
            self.set_enabled(false, window, cx);
        }
        DismissDecision::Dismiss(true)
    }
}

impl Focusable for SettingsSyncModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsSyncModal {
    fn new(
        engine: Entity<SettingsSyncEngine>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let label_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Name of this device", window, cx);
            editor.set_text(settings_sync::default_host_label(), window, cx);
            editor
        });
        let subscriptions = Vec::from([
            cx.observe_in(&engine, window, |modal, engine, window, cx| {
                if modal.loaded_for != Some(Self::lists_key(engine.read(cx))) {
                    modal.load_lists(window, cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(&engine, window, |modal, _, event, window, cx| match event {
                SettingsSyncEvent::HostsChanged => modal.load_lists(window, cx),
            }),
            cx.observe_flag::<SettingsSyncFeatureFlag, _>(window, |is_enabled, _, _, cx| {
                if !*is_enabled {
                    cx.emit(DismissEvent);
                }
            }),
        ]);
        engine.update(cx, |_, cx| cx.notify());
        let mut modal = Self {
            engine,
            workspace,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            label_editor,
            shown_own_label: None,
            hosts: Vec::new(),
            history: None,
            loaded_for: None,
            load_error: None,
            operation_error: None,
            is_running: false,
            _load: Task::ready(()),
            _join: Task::ready(()),
            _confirmation: Task::ready(()),
            _subscriptions: subscriptions,
        };
        modal.load_lists(window, cx);
        modal
    }

    fn lists_key(engine: &SettingsSyncEngine) -> (Option<u32>, Option<u64>) {
        (
            engine.account_id(),
            engine.last_sync().map(|last_sync| last_sync.version),
        )
    }

    fn load_lists(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine.read(cx);
        let key = Self::lists_key(engine);
        self.loaded_for = Some(key);
        self.load_error = None;
        if key.0.is_none() {
            self.hosts.clear();
            self.history = None;
            self._load = Task::ready(());
            cx.notify();
            return;
        }
        let (hosts, history) = (engine.list_hosts(cx), engine.list_history(cx));
        self._load = cx.spawn_in(window, async move |modal, cx| {
            let loaded = futures::try_join!(hosts, history);
            modal
                .update_in(cx, |modal, window, cx| {
                    match loaded {
                        Ok((hosts, history)) => {
                            modal.hosts = hosts;
                            modal.history = Some(history);
                            modal.show_own_label(window, cx);
                        }
                        Err(error) => modal.load_error = Some(format!("{error:#}").into()),
                    }
                    cx.notify();
                })
                .ok();
        });
    }

    fn own_host(&self, cx: &App) -> Option<&SyncedSettingsHost> {
        let system_id = self.engine.read(cx).system_id()?;
        self.hosts.iter().find(|host| host.system_id == system_id)
    }

    /// Puts the registered name of this device into the name field when that name changes,
    /// so that a reload of the lists does not overwrite what the user types.
    fn show_own_label(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let own_label = self.own_host(cx).map(|host| host.label.clone());
        if own_label.is_none() || own_label == self.shown_own_label {
            return;
        }
        self.shown_own_label = own_label.clone();
        self.label_editor.update(cx, |editor, cx| {
            editor.set_text(own_label.unwrap_or_default(), window, cx);
        });
    }

    /// A button of the dialog. The second click of a double click is no second order: by
    /// then the first one may have put another button under the pointer.
    fn action_button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        Button::new(id, label)
            .style(ButtonStyle::Outlined)
            .disabled(self.is_running)
            .on_click(Self::on_click(cx, action))
    }

    fn finish_operation(&mut self, error: Option<&anyhow::Error>, cx: &mut Context<Self>) {
        self.is_running = false;
        if let Some(error) = error {
            self.show_error(format!("{error:#}").into(), cx);
        }
        cx.notify();
    }

    fn show_error(&mut self, error: SharedString, cx: &mut Context<Self>) {
        self.operation_error = Some(error);
        self.scroll_handle.set_offset(Point::default());
        cx.notify();
    }

    /// Runs an operation of the engine to its end, also when this modal closes first.
    /// A failure is shown here, or as a notification once the modal is gone.
    fn run(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        operation: impl FnOnce(
            &mut SettingsSyncEngine,
            &mut Context<SettingsSyncEngine>,
        ) -> Task<Result<()>>,
    ) {
        self.operation_error = None;
        self.is_running = true;
        let operation = self.engine.update(cx, operation);
        cx.spawn_in(window, async move |modal, cx| {
            let result = operation.await;
            let shown = modal.update(cx, |modal, cx| {
                modal.finish_operation(result.as_ref().err(), cx)
            });
            if shown.is_ok() { Ok(()) } else { result }
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
        cx.notify();
    }

    fn run_confirmed(
        &mut self,
        message: &str,
        detail: &str,
        confirm: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        operation: impl FnOnce(
            &mut SettingsSyncEngine,
            &mut Context<SettingsSyncEngine>,
        ) -> Task<Result<()>>
        + 'static,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            message,
            Some(detail),
            &[confirm, "Cancel"],
            cx,
        );
        self.is_running = true;
        cx.notify();
        self._confirmation = cx.spawn_in(window, async move |modal, cx| {
            let is_confirmed = answer.await.ok() == Some(0);
            modal
                .update_in(cx, |modal, window, cx| {
                    if is_confirmed {
                        modal.run(window, cx, operation);
                    } else {
                        modal.finish_operation(None, cx);
                    }
                })
                .ok();
        });
    }

    fn apply_first_sync(
        &mut self,
        preview: Arc<FirstSyncPreview>,
        choice: FirstSyncChoice,
        cx: &mut Context<Self>,
    ) {
        self.operation_error = None;
        self.engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview, choice, cx)
        });
    }

    fn remove_host(
        &mut self,
        host_system_id: String,
        host_label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_confirmed(
            &format!("Remove {host_label} from settings sync?"),
            "The device stops syncing until settings sync is turned on there again. \
             A group that loses its last device is deleted with its cloud copy and history.",
            "Remove",
            window,
            cx,
            |engine, cx| engine.remove_host(host_system_id, cx),
        );
    }

    fn restore(
        &mut self,
        group_id: String,
        version: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_confirmed(
            &format!("Restore version {version} of the synced settings?"),
            "The synced settings in the settings file of this device are replaced by \
             that version, also the ones that were changed here since the last sync. \
             Settings that stay on this device are not touched. \
             While settings sync is on, the other devices of the group follow.",
            "Restore",
            window,
            cx,
            move |engine, cx| engine.restore_revision(group_id, version, cx),
        );
    }

    fn erase(&mut self, scope: EraseScope, window: &mut Window, cx: &mut Context<Self>) {
        let (question, detail) = match scope {
            EraseScope::Group => (
                "Erase the cloud copy of this device's sync group?",
                "The synced settings of the group and their history are deleted from Zed Cloud, \
                 and settings sync is turned off on this device. \
                 The other devices of the group stop syncing and ask before they upload again. \
                 Apart from this switch, settings files stay as they are.",
            ),
            EraseScope::Account => (
                "Erase the cloud copies of all your sync groups?",
                "Every synced copy of your settings, its history and the list of your devices \
                 are deleted from Zed Cloud, and settings sync is turned off on this device. \
                 Your other devices stop syncing and ask before they upload again. \
                 Apart from this switch, settings files stay as they are.",
            ),
        };
        self.run_confirmed(question, detail, "Erase", window, cx, move |engine, cx| {
            engine.erase_cloud_data(scope, cx)
        });
    }

    fn on_click(
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |modal, event: &ClickEvent, window, cx| {
            if event.click_count() <= 1 {
                action(modal, window, cx);
            }
        })
    }

    fn set_enabled(&mut self, is_enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.run(window, cx, move |engine, cx| {
            engine.set_enabled(is_enabled, cx)
        });
    }

    fn typed_label(&self, cx: &App) -> Option<String> {
        let label = self.label_editor.read(cx).text(cx);
        let label = label.trim();
        (!label.is_empty()).then(|| label.to_string())
    }

    /// Reads the device list again first: a move of the last device of a group deletes that
    /// group's cloud copy, and the list on screen may be old.
    fn join(
        &mut self,
        group: SyncedSettingsGroupTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = self.engine.read(cx);
        let (hosts, system_id) = (engine.list_hosts(cx), engine.system_id());
        let typed_label = self.typed_label(cx);
        self.operation_error = None;
        self.is_running = true;
        cx.notify();
        self._join = cx.spawn_in(window, async move |modal, cx| {
            let hosts = match hosts.await {
                Ok(hosts) => hosts,
                Err(error) => {
                    modal
                        .update(cx, |modal, cx| modal.finish_operation(Some(&error), cx))
                        .ok();
                    return;
                }
            };
            let own_host = hosts
                .iter()
                .find(|host| Some(&host.system_id) == system_id.as_ref());
            let label = own_host
                .map(|host| host.label.clone())
                .or(typed_label)
                .unwrap_or_else(settings_sync::default_host_label);
            let empties_its_group = own_host.is_some_and(|own_host| {
                let stays = match &group {
                    SyncedSettingsGroupTarget::Existing { group_id } => {
                        *group_id == own_host.group_id
                    }
                    SyncedSettingsGroupTarget::New => false,
                };
                let group_size = hosts
                    .iter()
                    .filter(|host| host.group_id == own_host.group_id)
                    .count();
                !stays && group_size == 1
            });
            modal
                .update_in(cx, |modal, window, cx| {
                    let join =
                        |engine: &mut SettingsSyncEngine, cx: &mut Context<SettingsSyncEngine>| {
                            engine.join_group(group, label, cx)
                        };
                    if empties_its_group {
                        modal.run_confirmed(
                            "Move this device to another sync group?",
                            "This device is the last one of its group. \
                             The group's cloud copy and its history are deleted \
                             when the device leaves.",
                            "Move",
                            window,
                            cx,
                            join,
                        );
                    } else {
                        modal.run(window, cx, join);
                    }
                })
                .ok();
        });
    }

    fn render_label_editor(&self, cx: &App) -> impl IntoElement {
        div()
            .flex_1()
            .px_2()
            .py_1()
            .border_1()
            .border_color(cx.theme().colors().border)
            .rounded_md()
            .child(self.label_editor.clone())
    }

    fn render_exclusions(&self, cx: &App) -> impl IntoElement {
        let list = |title: &'static str, pointers: Vec<String>| {
            v_flex()
                .child(Label::new(title).size(LabelSize::Small))
                .child(
                    Label::new(pointers.join(", "))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        };
        let own = settings_sync::exclude_list(cx);
        v_flex()
            .gap_1()
            .when(!own.is_empty(), |exclusions| {
                exclusions.child(list("Excluded by your settings:", own))
            })
            .child(list(
                "Always excluded, also inside platform, release channel and profile blocks:",
                settings_sync::built_in_exclusions(),
            ))
    }

    fn render_consent(&self, cloud_copy_removed: bool, cx: &mut Context<Self>) -> Section {
        let headline = if cloud_copy_removed {
            "Settings Sync Was Reset"
        } else {
            "Turn On Settings Sync?"
        };
        Section::new().header(SectionHeader::new(headline)).child(
            v_flex()
                .gap_2()
                .when(cloud_copy_removed, |consent| {
                    consent.child(Label::new(
                        "The cloud copy of these settings was erased, or this device was \
                         removed from settings sync or moved to another group. \
                         Nothing is uploaded until you turn settings sync on again.",
                    ))
                })
                .child(Label::new(
                    "Your settings file is uploaded to Zed Cloud, stored for your account, \
                     and kept in step with the other devices \
                     that you put into the same sync group. \
                     This device is listed there under the name that you give it and this \
                     machine's Zed system ID, the same ID that Zed sends with telemetry.",
                ))
                .child(Label::new(
                    "Settings can hold values that you consider sensitive, for example in \
                     URLs and command arguments. \
                     Secrets that Zed keeps in the system keychain are never uploaded, \
                     and the settings listed below stay on this device.",
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            self.action_button("cancel-consent", "Cancel", cx, |_, _, cx| {
                                cx.emit(DismissEvent)
                            }),
                        )
                        .child(self.action_button(
                            "accept-consent",
                            "Turn On Settings Sync",
                            cx,
                            |modal, window, cx| {
                                modal.run(window, cx, |engine, cx| engine.accept_consent(cx));
                            },
                        ))
                        .child(
                            Button::new("privacy-policy", "Privacy Policy")
                                .color(Color::Muted)
                                .on_click(Self::on_click(cx, |_, _, cx| {
                                    cx.open_url(PRIVACY_POLICY_URL)
                                })),
                        ),
                )
                .child(self.render_exclusions(cx)),
        )
    }

    fn render_join_group(&self, cx: &mut Context<Self>) -> Section {
        // Without the device list, a new group would be offered to an account that has one.
        let is_list_loaded = self.history.is_some() && self.load_error.is_none();
        let mut join_buttons = hosts_by_group(&self.hosts)
            .into_iter()
            .map(|(group_id, hosts)| {
                let group_id = group_id.to_string();
                let label = format!("Sync with {}", group_label(&hosts));
                let join_id = SharedString::from(format!("join-{group_id}"));
                let button = self
                    .action_button(join_id, label.clone(), cx, move |modal, window, cx| {
                        let group = SyncedSettingsGroupTarget::Existing {
                            group_id: group_id.clone(),
                        };
                        modal.join(group, window, cx);
                    })
                    .truncate(true)
                    .tooltip(Tooltip::text(label));
                div().self_start().min_w_0().max_w_full().child(button)
            })
            .collect::<Vec<_>>();
        join_buttons.push(h_flex().child(self.action_button(
            "join-new",
            "Start a New Group",
            cx,
            |modal, window, cx| {
                modal.join(SyncedSettingsGroupTarget::New, window, cx);
            },
        )));
        Section::new()
            .header(SectionHeader::new("Choose What This Device Syncs With"))
            .child(
                v_flex()
                    .gap_2()
                    .child(Label::new(
                        "Devices in one group share their settings. \
                         Devices in different groups keep different settings.",
                    ))
                    .map(|choice| {
                        if is_list_loaded {
                            choice
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(Label::new("This device:"))
                                        .child(self.render_label_editor(cx)),
                                )
                                .children(join_buttons)
                        } else if self.load_error.is_none() {
                            choice.child(
                                Label::new("Reading your devices…")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        } else {
                            choice
                        }
                    })
                    .child(h_flex().child(self.action_button(
                        "turn-off",
                        "Turn Off Settings Sync",
                        cx,
                        |modal, window, cx| modal.set_enabled(false, window, cx),
                    ))),
            )
    }

    fn render_first_sync(
        &self,
        preview: &Arc<FirstSyncPreview>,
        cx: &mut Context<Self>,
    ) -> Section {
        let selected_choice = self.engine.read(cx).first_sync_choice();
        let choices = [
            (FirstSyncChoice::Merge, "Merge"),
            (FirstSyncChoice::KeepCloud, "Keep Cloud"),
            (FirstSyncChoice::KeepLocal, "Keep Local"),
        ];
        let selected_index = choices
            .iter()
            .position(|(choice, _)| *choice == selected_choice)
            .unwrap_or(0);
        let choice_buttons = choices.map(|(choice, label)| {
            ToggleButtonSimple::new(
                label,
                Self::on_click(cx, move |modal, _, cx| {
                    modal
                        .engine
                        .update(cx, |engine, cx| engine.select_first_sync_choice(choice, cx))
                }),
            )
        });
        let selected = preview
            .options
            .iter()
            .find(|option| option.choice == selected_choice);
        let change_list = |title: &str, changes: &[Change]| {
            let lines = match changes {
                [] => Vec::from([String::from("no changes")]),
                changes => changes.iter().map(describe_change).collect(),
            };
            v_flex()
                .child(Label::new(title.to_string()))
                .children(lines.into_iter().map(|line| {
                    Label::new(line)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .buffer_font(cx)
                }))
        };
        Section::new()
            .header(SectionHeader::new("Combine Your Settings"))
            .child(
                v_flex()
                    .gap_2()
                    .child(Label::new(
                        "This device and its sync group hold different settings. \
                         Merge keeps what only one side has \
                         and takes the group's value where both differ.",
                    ))
                    .child(
                        ToggleButtonGroup::single_row("first-sync-choice", choice_buttons)
                            .selected_index(selected_index)
                            .style(ToggleButtonGroupStyle::Outlined)
                            .auto_width(),
                    )
                    .children(selected.map(|option| {
                        v_flex()
                            .gap_2()
                            .child(change_list("On this device:", &option.local_changes))
                            .child(change_list("In the cloud:", &option.cloud_changes))
                    }))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .debug_selector(|| String::from("apply-first-sync"))
                                    .child(self.action_button("apply-first-sync", "Apply", cx, {
                                        let preview = preview.clone();
                                        move |modal, _, cx| {
                                            let preview = preview.clone();
                                            modal.apply_first_sync(preview, selected_choice, cx)
                                        }
                                    })),
                            )
                            .child(self.action_button(
                                "turn-off",
                                "Turn Off Settings Sync",
                                cx,
                                |modal, window, cx| modal.set_enabled(false, window, cx),
                            )),
                    ),
            )
    }

    fn render_status(&self, cx: &mut Context<Self>) -> Section {
        let engine = self.engine.read(cx);
        let status = engine.status().clone();
        let is_off = status == SyncStatus::Off;
        let last_sync = engine.last_sync().map(|last_sync| {
            let group = hosts_by_group(&self.hosts)
                .get(last_sync.group_id.as_str())
                .map(|hosts| format!(", with {}", group_label(hosts)))
                .unwrap_or_default();
            format!(
                "Last synced {}, cloud version {}{group}",
                format_time(OffsetDateTime::from(last_sync.at)),
                last_sync.version,
            )
        });
        let backups = format!(
            "Before sync, a restore or \"Use Mine\" changes the settings file, \
             the file is copied to {}.",
            engine.backups_dir().display()
        );
        let stop_action = match &status {
            SyncStatus::Stopped(reason) => Some(stop_action(reason)),
            _ => None,
        }
        .filter(|(_, action)| *action != NoticeAction::OpenStatus);
        Section::new().header(SectionHeader::new("Status")).child(
            v_flex()
                .gap_2()
                .child(Label::new(status_text(&status)))
                .children(last_sync.map(|last_sync| {
                    Label::new(last_sync)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                }))
                .child(
                    h_flex()
                        .gap_2()
                        .child(self.action_button(
                            "toggle-sync",
                            if is_off {
                                "Turn On Settings Sync"
                            } else {
                                "Turn Off Settings Sync"
                            },
                            cx,
                            move |modal, window, cx| modal.set_enabled(is_off, window, cx),
                        ))
                        .when(!is_off && status != SyncStatus::SignedOut, |buttons| {
                            buttons.child(self.action_button(
                                "sync-now",
                                "Sync Now",
                                cx,
                                |modal, window, cx| {
                                    modal.operation_error = None;
                                    modal.engine.update(cx, |engine, _| engine.refresh());
                                    modal.load_lists(window, cx);
                                },
                            ))
                        })
                        .when(status == SyncStatus::SignedOut, |buttons| {
                            buttons.child(self.action_button(
                                "sign-in",
                                "Sign In",
                                cx,
                                |_, window, cx| {
                                    window.dispatch_action(client::SignIn.boxed_clone(), cx)
                                },
                            ))
                        })
                        .children(stop_action.map(|(label, action)| {
                            self.action_button("stop-action", label, cx, move |_, window, cx| {
                                window.dispatch_action(action.boxed_clone(), cx);
                                cx.emit(DismissEvent);
                            })
                        })),
                )
                .child(
                    Label::new("Turning settings sync off keeps the cloud copy.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(backups)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
    }

    fn render_errors(&self, cx: &mut Context<Self>) -> Option<Section> {
        if self.operation_error.is_none() && self.load_error.is_none() {
            return None;
        }
        let load_error = self.load_error.clone().map(|error| {
            action_row(
                format!("The devices and the history could not be read: {error}"),
                Color::Error,
                self.action_button("reload", "Try Again", cx, |modal, window, cx| {
                    modal.load_lists(window, cx)
                }),
            )
        });
        Some(
            Section::new().child(
                v_flex()
                    .gap_1()
                    .children(self.operation_error.clone().map(|error| {
                        Label::new(format!("That did not work: {error}"))
                            .size(LabelSize::Small)
                            .color(Color::Error)
                    }))
                    .children(load_error),
            ),
        )
    }

    fn render_conflicts(&self, conflicts: &[SyncConflict], cx: &mut Context<Self>) -> Section {
        let rows = conflicts.iter().enumerate().map(|(index, conflict)| {
            let conflict = conflict.clone();
            action_row(
                format!("Kept {}", describe_conflict(&conflict)),
                Color::Default,
                self.action_button(
                    ("use-mine", index),
                    "Use Mine",
                    cx,
                    move |modal, window, cx| {
                        let conflict = conflict.clone();
                        modal.run(window, cx, |engine, cx| {
                            engine.revert_conflict(conflict, cx)
                        });
                    },
                ),
            )
        });
        Section::new()
            .header(SectionHeader::new("Settings Kept From Other Devices"))
            .child(
                v_flex()
                    .gap_1()
                    .children(rows)
                    .child(h_flex().child(self.action_button(
                        "dismiss-conflicts",
                        "Dismiss",
                        cx,
                        |modal, _, cx| {
                            modal.operation_error = None;
                            modal
                                .engine
                                .update(cx, |engine, cx| engine.dismiss_conflicts(cx));
                        },
                    ))),
            )
    }

    /// `with_own_controls` is false where the name field of this device is on screen already.
    fn render_devices(&self, with_own_controls: bool, cx: &mut Context<Self>) -> Section {
        let system_id = self.engine.read(cx).system_id();
        let own_group = self.own_host(cx).map(|host| host.group_id.clone());
        let mut groups = hosts_by_group(&self.hosts).into_iter().collect::<Vec<_>>();
        groups.sort_by_key(|(group_id, _)| own_group.as_deref() != Some(*group_id));
        let group_rows = groups
            .into_iter()
            .map(|(group_id, hosts)| {
                let is_own_group = own_group.as_deref() == Some(group_id);
                let title = match (&own_group, is_own_group) {
                    (_, true) => "The group of this device",
                    (Some(_), false) => "Another group",
                    (None, false) => "Group",
                };
                let host_rows = hosts.into_iter().map(|host| {
                    let is_this_device = Some(&host.system_id) == system_id.as_ref();
                    let last_synced = match &host.last_synced_at {
                        Some(timestamp) => {
                            format!("last synced {}", format_unix_time(timestamp.0.timestamp()))
                        }
                        None => String::from("never synced"),
                    };
                    let name = if is_this_device {
                        format!("{} (this device)", host.label)
                    } else {
                        host.label.clone()
                    };
                    let (host_system_id, host_label) = (host.system_id.clone(), host.label.clone());
                    action_row(
                        format!("{name}, {last_synced}"),
                        Color::Default,
                        self.action_button(
                            SharedString::from(format!("remove-{host_system_id}")),
                            "Remove",
                            cx,
                            move |modal, window, cx| {
                                modal.remove_host(host_system_id.clone(), &host_label, window, cx);
                            },
                        ),
                    )
                });
                let group_id = group_id.to_string();
                v_flex()
                    .gap_1()
                    .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                    .children(host_rows)
                    .when(is_own_group && with_own_controls, |group| {
                        group
                            .child(h_flex().gap_2().child(self.render_label_editor(cx)).child(
                                self.action_button(
                                    "rename",
                                    "Rename This Device",
                                    cx,
                                    |modal, window, cx| {
                                        let Some(label) = modal.typed_label(cx) else {
                                            modal.show_error(
                                                "Enter a name for this device.".into(),
                                                cx,
                                            );
                                            return;
                                        };
                                        modal.run(window, cx, |engine, cx| {
                                            engine.rename_this_host(label, cx)
                                        });
                                    },
                                ),
                            ))
                            .child(h_flex().child(self.action_button(
                                "move-new",
                                "Move This Device to a New Group",
                                cx,
                                |modal, window, cx| {
                                    modal.join(SyncedSettingsGroupTarget::New, window, cx);
                                },
                            )))
                    })
                    .when(own_group.is_some() && !is_own_group, |group| {
                        group.child(h_flex().child(self.action_button(
                            SharedString::from(format!("move-{group_id}")),
                            "Move This Device Here",
                            cx,
                            move |modal, window, cx| {
                                let group = SyncedSettingsGroupTarget::Existing {
                                    group_id: group_id.clone(),
                                };
                                modal.join(group, window, cx);
                            },
                        )))
                    })
            })
            .collect::<Vec<_>>();
        Section::new()
            .header(SectionHeader::new("Devices"))
            .child(v_flex().gap_3().children(group_rows))
    }

    fn render_history(
        &self,
        history: &ListSyncedSettingsHistoryResponse,
        cx: &mut Context<Self>,
    ) -> Section {
        let rows = history.revisions.iter().map(|revision| {
            let version = revision.version;
            let device = self
                .hosts
                .iter()
                .find(|host| host.system_id == revision.system_id)
                .map_or("a removed device", |host| host.label.as_str());
            let description = format!(
                "Version {version}, {}, from {device}",
                format_unix_time(revision.created_at.0.timestamp())
            );
            let group_id = history.group_id.clone();
            action_row(
                description,
                Color::Default,
                self.action_button(
                    ("restore", version as usize),
                    "Restore",
                    cx,
                    move |modal, window, cx| {
                        if let Some(group_id) = group_id.clone() {
                            modal.restore(group_id, version, window, cx);
                        }
                    },
                ),
            )
        });
        Section::new()
            .header(SectionHeader::new("History"))
            .child(v_flex().gap_1().children(rows))
    }

    fn render_cloud_data(&self, cx: &mut Context<Self>) -> Section {
        let is_in_a_group = self.own_host(cx).is_some();
        let mut erase_button = |id: &'static str, label: &'static str, scope| {
            self.action_button(id, label, cx, move |modal, window, cx| {
                modal.erase(scope, window, cx)
            })
        };
        let erase_group = is_in_a_group.then(|| {
            erase_button(
                "erase-group",
                "Erase This Group's Cloud Copy",
                EraseScope::Group,
            )
        });
        let erase_account = erase_button(
            "erase-account",
            "Erase All My Cloud Copies",
            EraseScope::Account,
        );
        Section::new()
            .header(SectionHeader::new("Cloud Data"))
            .child(h_flex().gap_2().children(erase_group).child(erase_account))
    }
}

impl Render for SettingsSyncModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = self.engine.read(cx);
        let decision = engine.pending_decision().cloned();
        let conflicts = engine.conflicts().to_vec();
        let status = engine.status().clone();
        let is_signed_in = engine.account_id().is_some();

        let mut modal = Modal::new("settings-sync", Some(self.scroll_handle.clone())).header(
            ModalHeader::new()
                .headline("Settings Sync")
                .show_dismiss_button(true),
        );
        if let Some(errors) = self.render_errors(cx) {
            modal = modal.section(errors);
        }
        modal = match &decision {
            Some(decision) => {
                let mut modal = match decision {
                    PendingDecision::Consent { cloud_copy_removed } => {
                        modal.section(self.render_consent(*cloud_copy_removed, cx))
                    }
                    PendingDecision::JoinGroup => modal.section(self.render_join_group(cx)),
                    PendingDecision::FirstSync(preview) => {
                        modal.section(self.render_first_sync(preview, cx))
                    }
                };
                let (offers_devices, with_own_controls) = match decision {
                    PendingDecision::Consent { .. } => (false, false),
                    PendingDecision::JoinGroup => (true, false),
                    PendingDecision::FirstSync(_) => (true, true),
                };
                if matches!(status, SyncStatus::Syncing | SyncStatus::Failed(_)) {
                    modal = modal.section(
                        Section::new().child(
                            Label::new(status_text(&status))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    );
                }
                if offers_devices && !self.hosts.is_empty() {
                    modal = modal.section(self.render_devices(with_own_controls, cx));
                }
                modal
            }
            None => {
                let mut modal = modal.section(self.render_status(cx));
                if !conflicts.is_empty() {
                    modal = modal.section(self.render_conflicts(&conflicts, cx));
                }
                if !self.hosts.is_empty() {
                    modal = modal.section(self.render_devices(true, cx));
                }
                if let Some(history) = self
                    .history
                    .as_ref()
                    .filter(|history| !history.revisions.is_empty())
                {
                    modal = modal.section(self.render_history(history, cx));
                }
                if is_signed_in {
                    modal = modal.section(self.render_cloud_data(cx));
                }
                modal.section(
                    Section::new()
                        .header(SectionHeader::new("Settings That Stay on This Device"))
                        .child(self.render_exclusions(cx)),
                )
            }
        };

        v_flex()
            .id("settings-sync-modal")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(40.))
            .max_h(vh(0.8, window))
            .overflow_hidden()
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(modal)
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fs::{FakeFs, Fs as _};
    use gpui::{Modifiers, TestAppContext, UpdateGlobal as _, VisualTestContext};
    use serde_json::json;
    use settings::SettingsStore;
    use settings_sync::{FakeSettingsSyncBackend, FakeSettingsSyncServer};

    use super::*;

    #[gpui::test]
    async fn test_modal_walks_through_enabling_and_shows_status(cx: &mut TestAppContext) {
        let (test_window, cx) = open_window(r#"{ "vim_mode": true }"#, cx).await;
        let (engine, fs) = (test_window.engine.clone(), test_window.fs.clone());

        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| engine.status().clone()),
            SyncStatus::Off
        );

        let consent = Some(PendingDecision::Consent {
            cloud_copy_removed: false,
        });
        modal.update_in(cx, |modal, window, cx| modal.set_enabled(true, window, cx));
        settle(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
            consent
        );
        modal.update_in(cx, |modal, window, cx| {
            modal.run(window, cx, |engine, cx| engine.accept_consent(cx))
        });
        settle(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
            Some(PendingDecision::JoinGroup)
        );

        modal.update_in(cx, |modal, window, cx| modal.set_enabled(false, window, cx));
        settle(cx);
        modal.update_in(cx, |modal, window, cx| modal.set_enabled(true, window, cx));
        settle(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
            consent
        );
        modal.update(cx, |_, cx| cx.emit(DismissEvent));
        drop(modal);
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.status().clone()),
                serde_json::from_str::<serde_json::Value>(
                    &fs.load(paths::settings_file()).await.unwrap()
                )
                .unwrap(),
                test_window.backend.pushes().len(),
            ),
            (
                SyncStatus::Off,
                json!({ "vim_mode": true, "settings_sync": { "enabled": false } }),
                0
            ),
            "a consent that is closed without an answer is declined, also after an earlier yes"
        );

        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        modal.update_in(cx, |modal, window, cx| modal.set_enabled(true, window, cx));
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            modal.run(window, cx, |engine, cx| engine.accept_consent(cx));
            cx.emit(DismissEvent);
        });
        drop(modal);
        settle(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
            Some(PendingDecision::JoinGroup),
            "closing the status right after the yes does not take the yes back"
        );
        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        let hosts = modal.read_with(cx, |modal, _| modal.hosts.clone());
        modal.update_in(cx, |modal, window, cx| {
            let group = SyncedSettingsGroupTarget::Existing {
                group_id: hosts[0].group_id.clone(),
            };
            modal.join(group, window, cx)
        });
        settle(cx);
        engine.update(cx, |engine, cx| {
            engine.select_first_sync_choice(FirstSyncChoice::KeepCloud, cx)
        });
        cx.run_until_parked();
        let apply = cx
            .debug_bounds("apply-first-sync")
            .expect("differing settings are combined only after a choice");
        cx.simulate_click(apply.center(), Modifiers::default());
        settle(cx);

        let (hosts, history) = modal.read_with(cx, |modal, _| {
            (
                modal
                    .hosts
                    .iter()
                    .map(|host| host.label.clone())
                    .collect::<Vec<_>>(),
                modal
                    .history
                    .iter()
                    .flat_map(|history| &history.revisions)
                    .map(|revision| revision.version)
                    .collect::<Vec<_>>(),
            )
        });
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.status().clone()),
                hosts,
                history,
                serde_json::from_str::<serde_json::Value>(
                    &fs.load(paths::settings_file()).await.unwrap()
                )
                .unwrap(),
            ),
            (
                SyncStatus::Synced,
                Vec::from([String::from("laptop"), settings_sync::default_host_label()]),
                Vec::from([1]),
                json!({ "theme": "One", "settings_sync": { "enabled": true } }),
            )
        );
    }

    #[gpui::test]
    async fn test_notifications_show_only_what_the_user_has_not_seen(cx: &mut TestAppContext) {
        let settings = r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#;
        let (test_window, cx) = open_window(settings, cx).await;
        let engine = test_window.engine.clone();
        settle(cx);
        assert_eq!(
            test_window.shown_notifications(cx),
            (true, false),
            "a pending consent is announced"
        );

        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        assert_eq!(
            test_window.shown_notifications(cx),
            (false, false),
            "the open status stands for the notification"
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.run(window, cx, |engine, cx| engine.accept_consent(cx))
        });
        settle(cx);
        modal.update(cx, |_, cx| cx.emit(DismissEvent));
        drop(modal);
        settle(cx);
        engine.update(cx, |engine, _| engine.refresh());
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
                test_window.shown_notifications(cx)
            ),
            (Some(PendingDecision::JoinGroup), (false, false)),
            "a choice that the status showed is not announced when the status closes, \
             nor by a later cycle that ends with it again"
        );

        let group_id = test_window.backend.hosts()[0].group_id.clone();
        let group = SyncedSettingsGroupTarget::Existing {
            group_id: group_id.clone(),
        };
        engine
            .update(cx, |engine, cx| {
                engine.join_group(group, String::from("desktop"), cx)
            })
            .await
            .unwrap();
        settle(cx);
        let Some(PendingDecision::FirstSync(preview)) =
            engine.read_with(cx, |engine, _| engine.pending_decision().cloned())
        else {
            panic!("differing settings are combined only after a choice");
        };
        assert_eq!(
            test_window.shown_notifications(cx),
            (true, false),
            "another choice is announced"
        );

        // The other side changes, and the choice is applied while the cycle that reads the
        // change runs.
        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        let backend = &test_window.backend;
        backend.write(
            &group_id,
            "laptop",
            json!({ "theme": "One", "tab_size": 2 }),
        );
        let fetches = backend.fetch_count();
        engine.update(cx, |engine, _| engine.refresh());
        while backend.fetch_count() == fetches {
            assert!(cx.executor().tick(), "the cycle asks the cloud");
        }
        modal.update(cx, |modal, cx| {
            modal.apply_first_sync(preview, FirstSyncChoice::KeepLocal, cx);
            cx.emit(DismissEvent)
        });
        drop(modal);
        settle(cx);
        let Some(PendingDecision::FirstSync(preview)) =
            engine.read_with(cx, |engine, _| engine.pending_decision().cloned())
        else {
            panic!("a choice is not carried out on what its preview did not show");
        };
        assert_eq!(
            test_window.shown_notifications(cx),
            (true, false),
            "a choice that was applied, and is asked again, is announced again"
        );

        engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview, FirstSyncChoice::Merge, cx)
        });
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.conflicts().len()),
                test_window.shown_notifications(cx)
            ),
            (1, (false, true)),
            "the setting that the cloud's value replaced is announced"
        );

        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        modal.update(cx, |_, cx| cx.emit(DismissEvent));
        drop(modal);
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.conflicts().len()),
                test_window.shown_notifications(cx)
            ),
            (1, (false, false)),
            "a conflict that the status listed is not announced again"
        );

        test_window
            .backend
            .write(&group_id, "laptop", json!({ "theme": "Three" }));
        let edited = r#"{ "theme": "Four", "settings_sync": { "enabled": true } }"#;
        test_window
            .fs
            .insert_file(paths::settings_file(), edited.as_bytes().to_vec())
            .await;
        test_window.load_settings_into_store(cx).await;
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.conflicts().len()),
                test_window.shown_notifications(cx)
            ),
            (1, (false, true)),
            "another edit of that setting that loses is announced"
        );

        let twice =
            r#"{ "theme": "Three", "theme": "Three", "settings_sync": { "enabled": true } }"#;
        test_window
            .fs
            .insert_file(paths::settings_file(), twice.as_bytes().to_vec())
            .await;
        test_window.load_settings_into_store(cx).await;
        settle(cx);
        assert_eq!(
            test_window.shown_notifications(cx),
            (true, true),
            "a stop that the user must end is announced"
        );

        // App notifications outlive the test's app.
        cx.update(|_, cx| {
            dismiss_app_notification(&NotificationId::unique::<StatusNotification>(), cx);
            dismiss_app_notification(&NotificationId::unique::<ConflictsNotification>(), cx);
        });
    }

    #[gpui::test]
    async fn test_destructive_actions_ask_first(cx: &mut TestAppContext) {
        let settings = r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#;
        let (test_window, cx) = open_window(settings, cx).await;
        let (engine, backend) = (test_window.engine.clone(), test_window.backend.clone());
        engine
            .update(cx, |engine, cx| engine.accept_consent(cx))
            .await
            .unwrap();
        settle(cx);
        engine
            .update(cx, |engine, cx| {
                engine.join_group(SyncedSettingsGroupTarget::New, String::from("desktop"), cx)
            })
            .await
            .unwrap();
        settle(cx);
        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        let laptop_group = backend
            .hosts()
            .into_iter()
            .find(|host| host.label == "laptop")
            .map(|host| host.group_id)
            .unwrap();

        let actions: [(
            &str,
            Box<dyn Fn(&mut SettingsSyncModal, &mut Window, &mut Context<SettingsSyncModal>)>,
        ); 3] = [
            (
                "Move",
                Box::new(move |modal, window, cx| {
                    let group = SyncedSettingsGroupTarget::Existing {
                        group_id: laptop_group.clone(),
                    };
                    modal.join(group, window, cx)
                }),
            ),
            (
                "Remove",
                Box::new(|modal, window, cx| {
                    modal.remove_host(String::from("laptop"), "laptop", window, cx)
                }),
            ),
            (
                "Erase",
                Box::new(|modal, window, cx| modal.erase(EraseScope::Account, window, cx)),
            ),
        ];
        let own_group = backend
            .hosts()
            .into_iter()
            .find(|host| host.label == "desktop")
            .map(|host| host.group_id)
            .unwrap();
        let edited = r#"{ "theme": "Edited", "settings_sync": { "enabled": true } }"#;
        test_window
            .fs
            .insert_file(paths::settings_file(), edited.as_bytes().to_vec())
            .await;
        test_window.load_settings_into_store(cx).await;
        settle(cx);
        let mut themes = Vec::new();
        for answer in ["Cancel", "Restore"] {
            modal.update_in(cx, |modal, window, cx| {
                modal.restore(own_group.clone(), 1, window, cx)
            });
            settle(cx);
            cx.simulate_prompt_answer(answer);
            settle(cx);
            let text = test_window.fs.load(paths::settings_file()).await.unwrap();
            themes.push(serde_json::from_str::<serde_json::Value>(&text).unwrap()["theme"].clone());
        }
        assert_eq!(themes, Vec::from([json!("Edited"), json!("One")]));

        let cloud = |backend: &FakeSettingsSyncBackend| {
            let mut hosts = backend
                .hosts()
                .into_iter()
                .map(|host| (host.label, host.group_id))
                .collect::<Vec<_>>();
            hosts.sort();
            hosts
        };
        for (confirm, action) in actions {
            let before = cloud(&backend);
            modal.update_in(cx, |modal, window, cx| action(modal, window, cx));
            settle(cx);
            let is_running_while_asked = modal.read_with(cx, |modal, _| modal.is_running);
            cx.simulate_prompt_answer("Cancel");
            settle(cx);
            assert_eq!(
                (
                    is_running_while_asked,
                    modal.read_with(cx, |modal, _| modal.is_running),
                    cloud(&backend)
                ),
                (true, false, before.clone()),
                "{confirm}: a no changes nothing"
            );

            modal.update_in(cx, |modal, window, cx| action(modal, window, cx));
            settle(cx);
            cx.simulate_prompt_answer(confirm);
            settle(cx);
            assert_eq!(
                (
                    modal.read_with(cx, |modal, _| modal.is_running),
                    cloud(&backend) == before
                ),
                (false, false),
                "{confirm}: a yes does it"
            );
        }
        assert_eq!(cloud(&backend), Vec::new());
    }

    #[gpui::test]
    async fn test_second_click_of_a_double_click_is_ignored(cx: &mut TestAppContext) {
        let (test_window, cx) = open_window("{}", cx).await;
        cx.dispatch_action(OpenStatus);
        settle(cx);
        let modal = test_window.modal(cx);
        let click_handler = modal.update(cx, |_, cx| {
            let handler = SettingsSyncModal::on_click(cx, |modal, _, _| modal.hosts.clear());
            Box::new(handler) as Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>
        });
        let click = |click_count| {
            ClickEvent::Mouse(gpui::MouseClickEvent {
                up: gpui::MouseUpEvent {
                    click_count,
                    ..gpui::MouseUpEvent::default()
                },
                ..gpui::MouseClickEvent::default()
            })
        };

        cx.update(|window, cx| click_handler(&click(2), window, cx));
        let after_second_click = modal.read_with(cx, |modal, _| modal.hosts.len());
        cx.update(|window, cx| click_handler(&click(1), window, cx));
        assert_eq!(
            (
                after_second_click,
                modal.read_with(cx, |modal, _| modal.hosts.len())
            ),
            (1, 0)
        );
    }

    struct TestWindow {
        fs: Arc<FakeFs>,
        backend: Arc<FakeSettingsSyncBackend>,
        engine: Entity<SettingsSyncEngine>,
        workspace: Entity<Workspace>,
    }

    impl TestWindow {
        fn modal(&self, cx: &mut VisualTestContext) -> Entity<SettingsSyncModal> {
            self.workspace
                .read_with(cx, |workspace, cx| {
                    workspace.active_modal::<SettingsSyncModal>(cx)
                })
                .expect("the action opens the modal")
        }

        /// Whether the status notification and the conflicts notification are on screen.
        fn shown_notifications(&self, cx: &mut VisualTestContext) -> (bool, bool) {
            let shown = self
                .workspace
                .read_with(cx, |workspace, _| workspace.notification_ids());
            (
                shown.contains(&NotificationId::unique::<StatusNotification>()),
                shown.contains(&NotificationId::unique::<ConflictsNotification>()),
            )
        }

        /// What the watcher of the settings file does after a save.
        async fn load_settings_into_store(&self, cx: &mut VisualTestContext) {
            let text = self.fs.load(paths::settings_file()).await.unwrap();
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(&text, cx).result().ok();
                })
            });
        }
    }

    /// Opens a window on a device "desktop" with the given settings file.
    /// The account has another device, "laptop", whose group holds `{ "theme": "One" }`.
    async fn open_window<'a>(
        settings_text: &str,
        cx: &'a mut TestAppContext,
    ) -> (TestWindow, &'a mut VisualTestContext) {
        let app_state = cx.update(|cx| {
            let app_state = workspace::AppState::test(cx);
            cx.set_staff(true);
            editor::init(cx);
            app_state
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            paths::config_dir(),
            json!({ "settings.json": settings_text }),
        )
        .await;
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        backend.write_as_new_host("laptop", json!({ "theme": "One" }));
        let server = FakeSettingsSyncServer::new(backend.clone(), "desktop");
        let state_dir = std::path::PathBuf::from("/settings_sync_state");
        let engine = cx.update(|cx| settings_sync::init_test(server, fs.clone(), state_dir, cx));
        cx.update(init);

        let project = project::Project::test(fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        drop(app_state);
        let test_window = TestWindow {
            fs,
            backend,
            engine,
            workspace,
        };
        (test_window, cx)
    }

    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..4 {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        }
    }
}
