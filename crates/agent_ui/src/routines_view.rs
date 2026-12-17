//! The Rotinas tab: the task agents that run on their own, what each did today, what waits for
//! your approval, and what runs next.

mod events;
mod runner;
pub(crate) mod schedule_modal;

use crate::task_agents_view;
use crate::{Agent, AgentPanel, AgentThreadSource, ThreadId};
use agent_routines::{RoutineRun, RoutineStore, RunStatus, RunTrigger, UpcomingRun};
use chrono::{Datelike as _, Local, NaiveDateTime, Weekday};
use fs::Fs;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Task, WeakEntity,
    Window, actions, px,
};
use i18n::t;
use project::Project;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use task_agents::{CronSchedule, RoutineEventKind, TaskAgent, load_task_agents};
use ui::{
    ContextMenu, EmptyState, PopoverMenu, PopoverTriggerArea, StatusTone, Tooltip, card, info_note,
    prelude::*, primary_button, progress_line, secondary_button, section_label, status_pill,
};
use util::ResultExt as _;
use util::path_list::PathList;
use workspace::{
    HideStatusItem, ItemHandle, StatusItemView, Workspace,
    item::{Item, ItemEvent, TabContentParams},
};

actions!(
    agent_routines,
    [
        /// Opens the Rotinas tab: the agents that run on their own and what they did today.
        OpenRoutines,
    ]
);

pub fn init(cx: &mut App) {
    agent_routines::init(cx);
    runner::init(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenRoutines, window, cx| {
            open(workspace, window, cx);
        });
    })
    .detach();
}

pub fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(existing) = workspace.item_of_type::<RoutinesView>(cx) {
        workspace.activate_item(&existing, true, true, window, cx);
        existing.update(cx, |view, cx| view.reload(cx));
        return;
    }
    let project = workspace.project().clone();
    let weak_workspace = workspace.weak_handle();
    let view = cx.new(|cx| RoutinesView::new(project, weak_workspace, cx));
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

pub struct RoutinesView {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    agents: Vec<TaskAgent>,
    /// Every enabled agent, for "Nova rotina".
    all_agents: Vec<TaskAgent>,
    loaded: bool,
    _load_task: Task<()>,
    _clock: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl RoutinesView {
    fn new(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let fs = project.read(cx).fs().clone();
        let mut subscriptions =
            vec![cx.observe_global::<task_agents::TaskAgentsRevision>(|this, cx| this.reload(cx))];
        if let Some(store) = RoutineStore::global(cx) {
            subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
        }
        // "Próxima às" and the day's header move with the clock.
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(30))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            project,
            workspace,
            fs,
            focus_handle: cx.focus_handle(),
            agents: Vec::new(),
            all_agents: Vec::new(),
            loaded: false,
            _load_task: Task::ready(()),
            _clock: clock,
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    fn worktree_roots(&self, cx: &App) -> Vec<(Arc<str>, PathBuf)> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .filter_map(|worktree| {
                let worktree = worktree.read(cx);
                worktree.as_local().map(|local| {
                    (
                        Arc::<str>::from(worktree.root_name_str()),
                        local.abs_path().to_path_buf(),
                    )
                })
            })
            .collect()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let roots = self.worktree_roots(cx);
        let fs = self.fs.clone();
        self._load_task = cx.spawn(async move |this, cx| {
            let (agents, errors) = load_task_agents(fs, roots).await;
            for error in errors {
                log::warn!(
                    "routines: skipped {}: {}",
                    error.path.display(),
                    error.message
                );
            }
            this.update(cx, |this, cx| {
                this.all_agents = agents.into_iter().filter(|agent| agent.enabled).collect();
                this.agents = this
                    .all_agents
                    .iter()
                    .filter(|agent| agent.triggers.is_routine())
                    .cloned()
                    .collect();
                this.loaded = true;
                cx.notify();
            })
            .log_err();
        });
    }

    fn store(&self, cx: &App) -> Option<Entity<RoutineStore>> {
        RoutineStore::global(cx)
    }

    fn set_paused(&mut self, agent_id: &str, paused: bool, cx: &mut Context<Self>) {
        if let Some(store) = self.store(cx) {
            store.update(cx, |store, cx| store.set_paused(agent_id, paused, cx));
        }
    }

    fn pause_all(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.agents.iter().map(|agent| agent.id.clone()).collect();
        if let Some(store) = self.store(cx) {
            store.update(cx, |store, cx| {
                for id in &ids {
                    store.set_paused(id, true, cx);
                }
            });
        }
    }

    fn pause_all_for_an_hour(&mut self, cx: &mut Context<Self>) {
        if let Some(store) = self.store(cx) {
            store.update(cx, |store, cx| {
                store.pause_all_until(Some(chrono::Utc::now() + chrono::Duration::hours(1)), cx)
            });
        }
    }

    fn resume_all(&mut self, cx: &mut Context<Self>) {
        if let Some(store) = self.store(cx) {
            store.update(cx, |store, cx| store.pause_all_until(None, cx));
        }
    }

    fn run_now(&mut self, agent: &TaskAgent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(runner) = runner::runner_for(&self.workspace, cx) else {
            return;
        };
        let agent = agent.clone();
        runner.update(cx, |runner, cx| runner.run_now(agent, window, cx));
    }

    fn discard(&mut self, run_id: &str, cx: &mut Context<Self>) {
        match runner::runner_for(&self.workspace, cx) {
            Some(runner) => runner.update(cx, |runner, cx| runner.discard(run_id, cx)),
            None => {
                if let Some(store) = self.store(cx) {
                    store.update(cx, |store, cx| store.forget_run(run_id, cx));
                }
            }
        }
    }

    /// Opens the run's thread in the Agent panel, where its pending action can be approved.
    fn open_thread(&mut self, run: &RoutineRun, window: &mut Window, cx: &mut App) {
        open_run_thread(&self.workspace, run, window, cx);
    }

    /// Opens "Nova rotina", on the given agent's agenda or on the first agent without one.
    fn open_schedule_modal(
        &mut self,
        agent_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.all_agents.is_empty() {
            self.open_agents(window, cx);
            return;
        }
        let agents: Vec<TaskAgent> = self
            .all_agents
            .iter()
            .filter(|agent| agent.source.is_editable())
            .cloned()
            .collect();
        let selected = match agent_id {
            Some(id) => agents.iter().position(|agent| agent.id == id),
            None => agents
                .iter()
                .position(|agent| agent.triggers.schedule.is_empty()),
        }
        .unwrap_or(0);
        let fs = self.fs.clone();
        let runner_workspace = self.workspace.clone();
        let on_save: schedule_modal::SaveSchedule =
            Box::new(move |agent, schedules, events, _, cx| {
                save_triggers(fs.clone(), agent.clone(), schedules, events, cx);
            });
        let on_run_now: schedule_modal::RunAgent = Box::new(move |agent, window, cx| {
            if let Some(runner) = runner::runner_for(&runner_workspace, cx) {
                runner.update(cx, |runner, cx| runner.run_now(agent, window, cx));
            }
        });
        let locked = agent_id.is_some();
        let kind = match agents.get(selected) {
            Some(agent)
                if agent_id.is_some()
                    && agent.triggers.schedule.is_empty()
                    && !agent.triggers.events.is_empty() =>
            {
                schedule_modal::ModalKind::Event
            }
            _ => schedule_modal::ModalKind::Schedule,
        };
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    schedule_modal::ScheduleModal::new(
                        agents,
                        selected,
                        locked,
                        kind,
                        on_save,
                        Some(on_run_now),
                        window,
                        cx,
                    )
                });
            })
            .log_err();
    }

    fn open_agents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                task_agents_view::open(workspace, window, cx)
            })
            .log_err();
    }

    fn render_routine_row(
        &self,
        agent: &TaskAgent,
        store: Option<&RoutineStore>,
        now: NaiveDateTime,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let paused = store.is_some_and(|store| store.is_paused(&agent.id));
        let running =
            store.is_some_and(|store| store.running().any(|run| run.agent_id == agent.id));
        let errors = agent_routines::schedule_errors(agent);
        let (status, tone) = if !errors.is_empty() {
            (t!("agent_ui.routines.status.error"), StatusTone::Error)
        } else if paused {
            (t!("agent_ui.routines.status.paused"), StatusTone::Warning)
        } else if running {
            (t!("agent_ui.routines.status.running"), StatusTone::Info)
        } else {
            (t!("agent_ui.routines.status.active"), StatusTone::Success)
        };
        let next: SharedString = if paused || !errors.is_empty() {
            t!("agent_ui.routines.next.stopped")
        } else if let Some(next) = agent_routines::next_run(agent, now) {
            describe_moment(next, now).into()
        } else if !agent.triggers.events.is_empty() {
            t!("agent_ui.routines.next.listening")
        } else {
            t!("agent_ui.routines.next.none")
        };
        let icon = if agent.triggers.schedule.is_empty() {
            IconName::BoltOutlined
        } else {
            IconName::Clock
        };
        let agent_id = agent.id.clone();
        let run_agent = agent.clone();
        let colors = cx.theme().colors();
        h_flex()
            .id(SharedString::from(format!("routine-{}", agent.id)))
            .group("routine-row")
            .w_full()
            .p_2p5()
            .gap_2p5()
            .rounded(Radius::Md.rems())
            .hover(|this| this.bg(colors.element_hover))
            .child(
                h_flex()
                    .size(px(30.))
                    .flex_none()
                    .justify_center()
                    .rounded(Radius::Md.rems())
                    .bg(colors.element_selected)
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Accent)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(agent.name.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        Label::new(routine_summary(agent))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                v_flex()
                    .flex_none()
                    .items_end()
                    .gap_0p5()
                    .child(status_pill(status, tone, cx))
                    .child(
                        Label::new(next)
                            .size(LabelSize::XSmall)
                            .color(Color::Placeholder)
                            .buffer_font(cx),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_0p5()
                    .visible_on_hover("routine-row")
                    .child(
                        IconButton::new(
                            SharedString::from(format!("routine-run-{}", agent.id)),
                            IconName::PlayOutlined,
                        )
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(t!("agent_ui.routines.run_now")))
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.run_now(&run_agent, window, cx),
                        )),
                    )
                    .child(
                        IconButton::new(
                            SharedString::from(format!("routine-edit-{}", agent.id)),
                            IconName::Pencil,
                        )
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(t!("agent_ui.routines.edit_schedule")))
                        .on_click(cx.listener({
                            let agent_id = agent.id.clone();
                            move |this, _, window, cx| {
                                this.open_schedule_modal(Some(&agent_id), window, cx)
                            }
                        })),
                    )
                    .child(
                        IconButton::new(
                            SharedString::from(format!("routine-pause-{}", agent.id)),
                            if paused {
                                IconName::PlayOutlined
                            } else {
                                IconName::DebugPause
                            },
                        )
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(if paused {
                            t!("agent_ui.routines.resume")
                        } else {
                            t!("agent_ui.routines.pause")
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_paused(&agent_id, !paused, cx)
                        })),
                    ),
            )
            .into_any_element()
    }

    fn render_list(
        &self,
        store: Option<&RoutineStore>,
        now: NaiveDateTime,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (paused, active): (Vec<&TaskAgent>, Vec<&TaskAgent>) = self
            .agents
            .iter()
            .partition(|agent| store.is_some_and(|store| store.is_paused(&agent.id)));
        let mut list = v_flex()
            .id("routines-list")
            .w(px(312.))
            .h_full()
            .flex_none()
            .p_3()
            .gap_1()
            .overflow_y_scroll();
        for (title, agents) in [
            (
                t!("agent_ui.routines.section.active", count = active.len()),
                active,
            ),
            (
                t!("agent_ui.routines.section.paused", count = paused.len()),
                paused,
            ),
        ] {
            if agents.is_empty() {
                continue;
            }
            list = list.child(div().pt_2().pb_1().child(section_label(title)));
            for agent in agents {
                list = list.child(self.render_routine_row(agent, store, now, cx));
            }
        }
        list.child(div().flex_1()).child(
            card(cx)
                .p_3()
                .gap_1p5()
                .child(section_label(t!("agent_ui.routines.how.title")))
                .child(
                    Label::new(t!("agent_ui.routines.how.body"))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
        )
    }

    fn render_waiting(&self, run: &RoutineRun, cx: &mut Context<Self>) -> AnyElement {
        let title = run
            .pending
            .as_ref()
            .map(|pending| pending.title.clone())
            .or_else(|| run.summary.clone())
            .unwrap_or_else(|| run.agent_name.clone());
        let detail = run.pending.as_ref().map(|pending| pending.detail.clone());
        card(cx)
            .p_3p5()
            .gap_2p5()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(run.agent_name.clone())
                            .size(LabelSize::Small)
                            .color(Color::Accent),
                    )
                    .child(
                        Label::new(format!(
                            "· {} · {}",
                            run.local_start().format("%H:%M"),
                            describe_trigger(&run.trigger)
                        ))
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                    )
                    .child(div().flex_1())
                    .child(status_pill(
                        t!("agent_ui.routines.status.needs_you"),
                        StatusTone::Warning,
                        cx,
                    )),
            )
            .child(Label::new(title).weight(FontWeight::MEDIUM))
            .when_some(detail, |this, detail| {
                this.child(
                    Label::new(detail)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        primary_button(
                            SharedString::from(format!("routine-open-{}", run.id)),
                            Some(IconName::Chat),
                            t!("agent_ui.routines.open_thread"),
                            None,
                            cx,
                        )
                        .on_click(cx.listener({
                            let run = run.clone();
                            move |this, _, window, cx| this.open_thread(&run, window, cx)
                        })),
                    )
                    .child(
                        secondary_button(
                            SharedString::from(format!("routine-discard-{}", run.id)),
                            None,
                            t!("agent_ui.routines.discard"),
                            true,
                            cx,
                        )
                        .on_click(cx.listener({
                            let run_id = run.id.clone();
                            move |this, _, _, cx| this.discard(&run_id, cx)
                        })),
                    ),
            )
            .into_any_element()
    }

    fn render_running(&self, run: &RoutineRun, cx: &mut Context<Self>) -> AnyElement {
        let minutes = (chrono::Utc::now() - run.started_at).num_minutes().max(0);
        card(cx)
            .p_3p5()
            .gap_2p5()
            .border_color(cx.theme().colors().border_focused)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(IconName::LoadCircle)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .child(Label::new(run.agent_name.clone()).size(LabelSize::Small))
                    .child(
                        Label::new(format!(
                            "· {} · {}",
                            describe_trigger(&run.trigger),
                            t!("agent_ui.routines.minutes", count = minutes)
                        ))
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(progress_line(0.5, cx)))
                    .child(
                        Label::new(t!(
                            "agent_ui.routines.tokens",
                            count = format_tokens(run.tokens)
                        ))
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder)
                        .buffer_font(cx),
                    ),
            )
            .into_any_element()
    }

    fn render_timeline(
        &self,
        today: &[&RoutineRun],
        upcoming: &[UpcomingRun],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let mut entries: Vec<(
            NaiveDateTime,
            SharedString,
            SharedString,
            Option<StatusTone>,
        )> = today
            .iter()
            .map(|run| {
                let tone = match run.status {
                    RunStatus::Succeeded => StatusTone::Success,
                    RunStatus::WaitingForYou => StatusTone::Warning,
                    RunStatus::Running => StatusTone::Info,
                    RunStatus::Failed | RunStatus::Interrupted => StatusTone::Error,
                    RunStatus::Skipped => StatusTone::Neutral,
                };
                let detail = run
                    .summary
                    .clone()
                    .or_else(|| run.error.clone())
                    .or_else(|| {
                        (run.status == RunStatus::Interrupted)
                            .then(|| t!("agent_ui.routines.error.interrupted").to_string())
                    })
                    .unwrap_or_else(|| describe_trigger(&run.trigger).to_string());
                (
                    run.local_start(),
                    run.agent_name.clone().into(),
                    detail.into(),
                    Some(tone),
                )
            })
            .collect();
        entries.extend(upcoming.iter().map(|run| {
            (
                run.at,
                run.agent_name.clone().into(),
                t!("agent_ui.routines.timeline.scheduled"),
                None,
            )
        }));
        entries.sort_by_key(|(at, ..)| *at);

        let count = entries.len();
        let mut column = v_flex().gap_0();
        for (index, (at, title, detail, tone)) in entries.into_iter().enumerate() {
            let is_last = index + 1 == count;
            let dot = match tone {
                Some(tone) => tone.dot(cx).size(px(10.)),
                None => div()
                    .flex_none()
                    .size(px(10.))
                    .rounded_full()
                    .border_1()
                    .border_color(colors.border_selected),
            };
            column = column.child(
                h_flex()
                    .items_start()
                    .gap_2p5()
                    .child(
                        div().w(px(40.)).flex_none().child(
                            Label::new(at.format("%H:%M").to_string())
                                .size(LabelSize::XSmall)
                                .color(if tone.is_some() {
                                    Color::Muted
                                } else {
                                    Color::Placeholder
                                })
                                .buffer_font(cx),
                        ),
                    )
                    .child(
                        v_flex()
                            .w(px(12.))
                            .flex_none()
                            .items_center()
                            .pt(px(3.))
                            .gap_1()
                            .child(dot)
                            .when(!is_last, |this| {
                                this.child(div().w(px(1.5)).h(px(30.)).bg(colors.border))
                            }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .pb_2()
                            .gap_0p5()
                            .child(Label::new(title).size(LabelSize::Small).color(
                                if tone.is_some() {
                                    Color::Default
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(
                                Label::new(detail)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Placeholder),
                            ),
                    ),
            );
        }
        if count == 0 {
            column = column.child(
                Label::new(t!("agent_ui.routines.timeline.empty"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        card(cx)
            .w(px(300.))
            .h_full()
            .flex_none()
            .p_4()
            .gap_2p5()
            .child(section_label(t!("agent_ui.routines.timeline.title")))
            .child(column)
    }

    fn render_day(
        &self,
        store: Option<&RoutineStore>,
        now: NaiveDateTime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let today: Vec<&RoutineRun> = store
            .map(|store| store.runs_on(now.date()))
            .unwrap_or_default();
        let waiting: Vec<&RoutineRun> = store
            .map(|store| store.waiting_for_you().collect())
            .unwrap_or_default();
        let running: Vec<&RoutineRun> = store
            .map(|store| store.running().collect())
            .unwrap_or_default();
        let paused = store
            .map(|store| store.paused().clone())
            .unwrap_or_default();
        let end_of_day = now.date().and_hms_opt(23, 59, 59).unwrap_or(now);
        let upcoming = agent_routines::upcoming_runs(&self.agents, &paused, now, end_of_day);
        let tokens: u64 = today.iter().map(|run| run.tokens).sum();

        let mut action_column = v_flex().flex_1().min_w_0().gap_2p5();
        if !waiting.is_empty() {
            action_column = action_column.child(section_label(t!(
                "agent_ui.routines.section.waiting",
                count = waiting.len()
            )));
            for run in &waiting {
                action_column = action_column.child(self.render_waiting(run, cx));
            }
        }
        if !running.is_empty() {
            action_column = action_column.child(div().pt_1p5().child(section_label(t!(
                "agent_ui.routines.section.running",
                count = running.len()
            ))));
            for run in &running {
                action_column = action_column.child(self.render_running(run, cx));
            }
        }
        if waiting.is_empty() && running.is_empty() {
            action_column = action_column.child(
                EmptyState::new(IconName::Check, t!("agent_ui.routines.quiet.title"))
                    .description(t!("agent_ui.routines.quiet.description")),
            );
        }

        let view = cx.entity().downgrade();
        let pause_menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (label, for_an_hour) in [
                (t!("agent_ui.routines.pause_hour"), true),
                (t!("agent_ui.routines.pause_until_resumed"), false),
            ] {
                let view = view.clone();
                menu = menu.entry(label, None, move |_, cx| {
                    view.update(cx, |view, cx| {
                        if for_an_hour {
                            view.pause_all_for_an_hour(cx)
                        } else {
                            view.pause_all(cx)
                        }
                    })
                    .log_err();
                });
            }
            menu
        });
        let paused_until = store.and_then(|store| store.paused_all_until());
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .p_5()
            .gap_4()
            .when_some(paused_until, |this, until| {
                this.child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(div().flex_1().child(info_note(
                            t!(
                                "agent_ui.routines.paused_until",
                                time = until.with_timezone(&Local).format("%H:%M")
                            ),
                            cx,
                        )))
                        .child(
                            secondary_button(
                                "routines-resume-all",
                                Some((IconName::PlayOutlined, Color::Muted)),
                                t!("agent_ui.routines.resume"),
                                true,
                                cx,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.resume_all(cx))),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_2p5()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                Label::new(describe_today(now))
                                    .size(LabelSize::Large)
                                    .weight(FontWeight::BOLD),
                            )
                            .child(
                                Label::new(t!(
                                    "agent_ui.routines.day_summary",
                                    runs = today.len(),
                                    waiting = waiting.len(),
                                    tokens = format_tokens(tokens)
                                ))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            ),
                    )
                    .child(
                        PopoverMenu::new("routines-pause-menu")
                            .menu(move |_, _| Some(pause_menu.clone()))
                            .trigger(PopoverTriggerArea::new(secondary_button(
                                "routines-pause-all",
                                Some((IconName::DebugPause, Color::Muted)),
                                t!("agent_ui.routines.pause_all"),
                                !self.agents.is_empty(),
                                cx,
                            ))),
                    )
                    .child(
                        primary_button(
                            "routines-new",
                            Some(IconName::Plus),
                            t!("agent_ui.routines.new"),
                            None,
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_schedule_modal(None, window, cx)
                        })),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .gap_5()
                    .child(action_column)
                    .child(self.render_timeline(&today, &upcoming, cx)),
            )
    }
}

impl Render for RoutinesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Local::now().naive_local();
        let store_entity = self.store(cx);
        let root = h_flex()
            .key_context("RoutinesView")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background);
        if self.loaded && self.agents.is_empty() {
            return root
                .justify_center()
                .child(
                    div().max_w(px(460.)).child(
                        EmptyState::new(
                            IconName::CountdownTimer,
                            t!("agent_ui.routines.empty.title"),
                        )
                        .description(t!("agent_ui.routines.empty.description"))
                        .action(
                            primary_button(
                                "routines-empty-open",
                                Some(IconName::Plus),
                                t!("agent_ui.routines.empty.action"),
                                None,
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    if this.all_agents.is_empty() {
                                        this.open_agents(window, cx)
                                    } else {
                                        this.open_schedule_modal(None, window, cx)
                                    }
                                },
                            )),
                        ),
                    ),
                )
                .into_any_element();
        }
        let store = store_entity.map(|store| store.read(cx).clone());
        let list = self.render_list(store.as_ref(), now, cx).into_any_element();
        let day = self
            .render_day(store.as_ref(), now, window, cx)
            .into_any_element();
        root.child(list)
            .child(div().w_px().h_full().bg(cx.theme().colors().border))
            .child(day)
            .into_any_element()
    }
}

impl Focusable for RoutinesView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for RoutinesView {}

impl Item for RoutinesView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        t!("agent_ui.routines.tab")
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .color(params.text_color())
            .into_any_element()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::CountdownTimer).color(Color::Muted))
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

/// "dias úteis · 09:00 e 14:00 · ao pedir revisão" for the routine's row.
fn routine_summary(agent: &TaskAgent) -> SharedString {
    let mut parts: Vec<String> = agent
        .triggers
        .schedule
        .iter()
        .map(|schedule| {
            CronSchedule::parse(&schedule.cron)
                .ok()
                .and_then(|cron| cron.describe())
                .unwrap_or_else(|| schedule.cron.clone())
        })
        .collect();
    parts.extend(
        agent
            .triggers
            .events
            .iter()
            .map(|event| describe_event(event.on).to_string()),
    );
    parts.join(" · ").into()
}

pub(crate) fn describe_event(event: RoutineEventKind) -> SharedString {
    match event {
        RoutineEventKind::PrReviewRequested => t!("agent_ui.routines.event.pr_review_requested"),
        RoutineEventKind::PrUpdated => t!("agent_ui.routines.event.pr_updated"),
        RoutineEventKind::Mention => t!("agent_ui.routines.event.mention"),
        RoutineEventKind::CiFailed => t!("agent_ui.routines.event.ci_failed"),
        RoutineEventKind::TagCreated => t!("agent_ui.routines.event.tag_created"),
    }
}

fn describe_trigger(trigger: &RunTrigger) -> SharedString {
    match trigger {
        RunTrigger::Schedule { .. } => t!("agent_ui.routines.trigger.schedule"),
        RunTrigger::Missed { .. } => t!("agent_ui.routines.trigger.missed"),
        RunTrigger::Event { event, subject } => t!(
            "agent_ui.routines.trigger.event",
            event = describe_event(*event),
            subject = subject
        ),
        RunTrigger::Agent { from } => t!("agent_ui.routines.trigger.agent", from = from),
        RunTrigger::Manual => t!("agent_ui.routines.trigger.manual"),
    }
}

/// "hoje 14:00", "amanhã 09:00" or "seg 21 09:00".
pub(crate) fn describe_moment(at: NaiveDateTime, now: NaiveDateTime) -> String {
    let time = at.format("%H:%M");
    let days = (at.date() - now.date()).num_days();
    match days {
        0 => t!("agent_ui.routines.moment.today", time = time).to_string(),
        1 => t!("agent_ui.routines.moment.tomorrow", time = time).to_string(),
        _ => format!(
            "{} {} {time}",
            task_agents::weekday_name(at.weekday()),
            at.day()
        ),
    }
}

fn describe_today(now: NaiveDateTime) -> SharedString {
    let weekday = match now.weekday() {
        Weekday::Mon => t!("agent_ui.routines.weekday.mon"),
        Weekday::Tue => t!("agent_ui.routines.weekday.tue"),
        Weekday::Wed => t!("agent_ui.routines.weekday.wed"),
        Weekday::Thu => t!("agent_ui.routines.weekday.thu"),
        Weekday::Fri => t!("agent_ui.routines.weekday.fri"),
        Weekday::Sat => t!("agent_ui.routines.weekday.sat"),
        Weekday::Sun => t!("agent_ui.routines.weekday.sun"),
    };
    let month = match now.month() {
        1 => t!("agent_ui.routines.month.1"),
        2 => t!("agent_ui.routines.month.2"),
        3 => t!("agent_ui.routines.month.3"),
        4 => t!("agent_ui.routines.month.4"),
        5 => t!("agent_ui.routines.month.5"),
        6 => t!("agent_ui.routines.month.6"),
        7 => t!("agent_ui.routines.month.7"),
        8 => t!("agent_ui.routines.month.8"),
        9 => t!("agent_ui.routines.month.9"),
        10 => t!("agent_ui.routines.month.10"),
        11 => t!("agent_ui.routines.month.11"),
        _ => t!("agent_ui.routines.month.12"),
    };
    t!(
        "agent_ui.routines.today",
        weekday = weekday,
        day = now.day(),
        month = month
    )
}

pub(crate) fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// Writes the agent's file with its new agenda and events, as the Agentes tab saves it.
pub(crate) fn save_triggers(
    fs: Arc<dyn Fs>,
    mut agent: TaskAgent,
    schedules: Vec<task_agents::RoutineSchedule>,
    events: Vec<task_agents::RoutineEvent>,
    cx: &mut App,
) {
    agent.triggers.schedule = schedules;
    agent.triggers.events = events;
    let markdown = match agent.to_markdown() {
        Ok(markdown) => markdown,
        Err(error) => {
            log::error!("routines: could not save /{}: {error:#}", agent.command);
            return;
        }
    };
    let path = agent.file_path;
    cx.spawn(async move |cx| {
        fs.atomic_write(path, markdown).await?;
        cx.update(task_agents::notify_task_agents_changed);
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

/// Opens the run's thread in the Agent panel, where its pending action can be approved.
fn open_run_thread(
    workspace: &WeakEntity<Workspace>,
    run: &RoutineRun,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(thread_id) = run
        .thread_id
        .as_deref()
        .and_then(|id| ThreadId::from_key_string(id).log_err())
    else {
        return;
    };
    let work_dirs = run
        .worktree
        .as_ref()
        .map(|worktree| PathList::new(&[worktree]));
    let title: SharedString = run.agent_name.clone().into();
    workspace
        .update(cx, |workspace, cx| {
            let Some(panel) = workspace.focus_panel::<AgentPanel>(window, cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    Agent::NativeAgent,
                    thread_id,
                    work_dirs,
                    Some(title),
                    true,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            });
        })
        .log_err();
}

/// The status bar chip: how many routines run and how many wait for you, with a menu to
/// reach them. Hidden while nothing runs, waits or is paused.
pub struct RoutinesStatusChip {
    workspace: WeakEntity<Workspace>,
    _observe_store: Option<Subscription>,
}

impl RoutinesStatusChip {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let observe_store =
            RoutineStore::global(cx).map(|store| cx.observe(&store, |_, _, cx| cx.notify()));
        Self {
            workspace: workspace.weak_handle(),
            _observe_store: observe_store,
        }
    }

    fn build_menu(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let store = RoutineStore::global(cx)?;
        let (waiting, running, paused_until): (Vec<RoutineRun>, Vec<RoutineRun>, _) = {
            let store = store.read(cx);
            (
                store.waiting_for_you().cloned().collect(),
                store.running().cloned().collect(),
                store.paused_all_until(),
            )
        };
        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (header, runs) in [
                (t!("agent_ui.routines.chip.waiting"), &waiting),
                (t!("agent_ui.routines.chip.running"), &running),
            ] {
                if runs.is_empty() {
                    continue;
                }
                menu = menu.header(header);
                for run in runs {
                    let what = run
                        .pending
                        .as_ref()
                        .map(|pending| pending.title.clone())
                        .unwrap_or_else(|| describe_trigger(&run.trigger).to_string());
                    let workspace = workspace.clone();
                    let run = run.clone();
                    menu = menu.entry(
                        format!("{} · {what}", run.agent_name),
                        None,
                        move |window, cx| open_run_thread(&workspace, &run, window, cx),
                    );
                }
            }
            if !waiting.is_empty() || !running.is_empty() {
                menu = menu.separator();
            }
            let open_workspace = workspace.clone();
            menu = menu.entry(
                t!("agent_ui.routines.chip.open"),
                None,
                move |window, cx| {
                    open_workspace
                        .update(cx, |workspace, cx| open(workspace, window, cx))
                        .log_err();
                },
            );
            let (label, until) = match paused_until {
                Some(_) => (t!("agent_ui.routines.resume"), None),
                None => (
                    t!("agent_ui.routines.pause_hour"),
                    Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                ),
            };
            menu.entry(label, None, move |_, cx| {
                if let Some(store) = RoutineStore::global(cx) {
                    store.update(cx, |store, cx| store.pause_all_until(until, cx));
                }
            })
        }))
    }
}

impl Render for RoutinesStatusChip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(store) = RoutineStore::global(cx) else {
            return div().into_any_element();
        };
        let (running, waiting, paused_until) = {
            let store = store.read(cx);
            (
                store.running().count(),
                store.waiting_for_you().count(),
                store.paused_all_until(),
            )
        };
        if running == 0 && waiting == 0 && paused_until.is_none() {
            return div().into_any_element();
        }
        let mut chip = h_flex()
            .id("routines-chip")
            .h(px(20.))
            .px_1p5()
            .gap_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|this| this.bg(cx.theme().colors().element_hover))
            .child(
                Icon::new(IconName::CountdownTimer)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .child(Label::new(t!("agent_ui.routines.tab")).size(LabelSize::Small));
        if let Some(until) = paused_until {
            chip = chip.child(
                Label::new(t!(
                    "agent_ui.routines.chip.paused",
                    time = until.with_timezone(&Local).format("%H:%M")
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        if running > 0 {
            chip = chip.child(
                Label::new(t!("agent_ui.routines.chip.running_count", count = running))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        if waiting > 0 {
            chip = chip.child(
                Label::new(t!("agent_ui.routines.chip.waiting_count", count = waiting))
                    .size(LabelSize::Small)
                    .color(Color::Warning),
            );
        }
        let workspace = self.workspace.clone();
        PopoverMenu::new("routines-chip-menu")
            .anchor(gpui::Anchor::BottomLeft)
            .menu(move |window, cx| Self::build_menu(workspace.clone(), window, cx))
            .trigger(PopoverTriggerArea::new(chip))
            .into_any_element()
    }
}

impl StatusItemView for RoutinesStatusChip {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _cx: &App) -> Option<HideStatusItem> {
        None
    }
}
