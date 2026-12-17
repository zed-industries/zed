//! The "Nova rotina" modal: which agent, on which days and at which times it runs, and what it
//! should do then. It edits the agent's whole agenda and hands it back to whoever opened it.

use chrono::{Local, NaiveTime, Timelike as _, Weekday};
use editor::{Editor, EditorEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    Subscription, Window, actions, px,
};
use i18n::t;
use std::collections::BTreeMap;
use task_agents::{
    CronSchedule, RoutineEvent, RoutineEventKind, RoutineSchedule, RoutineWorkspace, TaskAgent,
    weekday_name,
};
use ui::{
    ContextMenu, KeyBinding, PopoverMenu, PopoverTriggerArea, Tooltip, info_note, modal_footer,
    modal_surface, prelude::*, primary_button, secondary_button, select_field, text_field,
};
use util::ResultExt as _;
use workspace::ModalView;

actions!(
    agent_routines,
    [
        /// Saves the agenda typed in "Nova rotina".
        CreateRoutine,
        /// Adds the time typed in "Nova rotina" to the routine's times.
        AddRoutineTime,
    ]
);

const WEEK: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];
const INTERVALS: [u32; 5] = [15, 30, 60, 120, 240];
const PREVIEW_RUNS: usize = 3;

/// The agent's new agenda and events.
pub type SaveSchedule =
    Box<dyn Fn(&TaskAgent, Vec<RoutineSchedule>, Vec<RoutineEvent>, &mut Window, &mut App)>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ModalKind {
    Schedule,
    Event,
}

const DEBOUNCES: [u32; 4] = [5, 10, 30, 60];
pub type RunAgent = Box<dyn Fn(TaskAgent, &mut Window, &mut App)>;

pub struct ScheduleModal {
    focus_handle: FocusHandle,
    agents: Vec<TaskAgent>,
    agent_index: usize,
    agent_locked: bool,
    kind: ModalKind,
    event_kind: RoutineEventKind,
    base_input: Entity<Editor>,
    /// Minutes to wait after the last change before the event starts a run.
    debounce: Option<u32>,
    weekdays: [bool; 7],
    times: Vec<NaiveTime>,
    /// Every this many minutes, in place of the times.
    interval: Option<u32>,
    adding_time: bool,
    time_input: Entity<Editor>,
    /// The agenda as a cron expression typed by hand, in place of days and times.
    cron_mode: bool,
    cron_input: Entity<Editor>,
    prompt: Entity<Editor>,
    error: Option<SharedString>,
    on_save: SaveSchedule,
    on_run_now: Option<RunAgent>,
    _subscriptions: Vec<Subscription>,
}

impl ScheduleModal {
    /// With one agent, the modal edits its agenda; with several, you pick the agent first.
    pub fn new(
        agents: Vec<TaskAgent>,
        selected: usize,
        agent_locked: bool,
        kind: ModalKind,
        on_save: SaveSchedule,
        on_run_now: Option<RunAgent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let base_input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("main", window, cx);
            editor
        });
        let time_input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("09:00", window, cx);
            editor
        });
        let cron_input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("0 9 * * 1-5", window, cx);
            editor
        });
        let prompt = cx.new(|cx| {
            let mut editor = Editor::auto_height(3, 8, window, cx);
            editor.set_placeholder_text(
                &t!("agent_ui.routines.modal.prompt_placeholder"),
                window,
                cx,
            );
            editor.set_soft_wrap();
            editor
        });
        let subscriptions = vec![
            cx.subscribe(&cron_input, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    this.error = None;
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            agents,
            agent_index: 0,
            agent_locked,
            kind,
            event_kind: RoutineEventKind::PrReviewRequested,
            base_input,
            debounce: None,
            weekdays: [true, true, true, true, true, false, false],
            times: vec![NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default()],
            interval: None,
            adding_time: false,
            time_input,
            cron_mode: false,
            cron_input,
            prompt,
            error: None,
            on_save,
            on_run_now,
            _subscriptions: subscriptions,
        };
        this.select_agent(selected, window, cx);
        window.focus(&this.prompt.focus_handle(cx), cx);
        this
    }

    fn select_agent(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.agents.len() {
            return;
        }
        self.agent_index = index;
        if let Some(event) = self.agent().and_then(|agent| agent.triggers.events.first()) {
            self.event_kind = event.on;
        }
        self.load_fields(window, cx);
    }

    fn set_kind(&mut self, kind: ModalKind, window: &mut Window, cx: &mut Context<Self>) {
        self.kind = kind;
        self.error = None;
        self.load_fields(window, cx);
        cx.notify();
    }

    fn set_event_kind(
        &mut self,
        event_kind: RoutineEventKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.event_kind = event_kind;
        self.load_fields(window, cx);
        cx.notify();
    }

    /// Loads what the agent already has for the chosen kind into the fields. Agendas the
    /// fields can't show open as cron.
    fn load_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(agent) = self.agent().cloned() else {
            return;
        };
        match self.kind {
            ModalKind::Schedule => {
                let schedules = agent.triggers.schedule;
                let prompt = schedules
                    .first()
                    .map(|schedule| schedule.prompt.clone())
                    .unwrap_or_default();
                self.prompt
                    .update(cx, |editor, cx| editor.set_text(prompt, window, cx));
                self.cron_mode = false;
                self.interval = None;
                if schedules.is_empty() {
                    return;
                }
                match fields_for(&schedules) {
                    Some((weekdays, times)) => {
                        self.weekdays = weekdays;
                        self.times = times;
                    }
                    None => {
                        self.cron_mode = true;
                        let expression = schedules
                            .first()
                            .map(|schedule| schedule.cron.clone())
                            .unwrap_or_default();
                        self.cron_input
                            .update(cx, |editor, cx| editor.set_text(expression, window, cx));
                    }
                }
            }
            ModalKind::Event => {
                let event = agent
                    .triggers
                    .events
                    .iter()
                    .find(|event| event.on == self.event_kind)
                    .cloned();
                let (prompt, base, debounce) = match event {
                    Some(event) => (
                        event.prompt.clone(),
                        event.base.clone().unwrap_or_default(),
                        event
                            .debounce_duration()
                            .ok()
                            .flatten()
                            .map(|duration| duration.num_minutes().max(1) as u32),
                    ),
                    None => (String::new(), String::new(), None),
                };
                self.prompt
                    .update(cx, |editor, cx| editor.set_text(prompt, window, cx));
                self.base_input
                    .update(cx, |editor, cx| editor.set_text(base, window, cx));
                self.debounce = debounce;
            }
        }
    }

    fn agent(&self) -> Option<&TaskAgent> {
        self.agents.get(self.agent_index)
    }

    fn selected_weekdays(&self) -> Vec<Weekday> {
        WEEK.iter()
            .zip(self.weekdays)
            .filter_map(|(day, on)| on.then_some(*day))
            .collect()
    }

    /// The agenda the fields describe: one cron per minute of the hour, so 09:00 and 14:30
    /// don't also run at 09:30 and 14:00.
    fn expressions(&self, cx: &App) -> Vec<String> {
        if self.cron_mode {
            let text = self.cron_input.read(cx).text(cx).trim().to_string();
            return if text.is_empty() {
                Vec::new()
            } else {
                vec![text]
            };
        }
        let weekdays = self.selected_weekdays();
        if let Some(minutes) = self.interval {
            let days = CronSchedule::expression_for(&weekdays, &[])
                .rsplit(' ')
                .next()
                .unwrap_or("*")
                .to_string();
            let expression = if minutes < 60 {
                format!("*/{minutes} * * * {days}")
            } else {
                format!("0 */{} * * {days}", minutes / 60)
            };
            return vec![expression];
        }
        let mut by_minute: BTreeMap<u32, Vec<NaiveTime>> = BTreeMap::new();
        for time in &self.times {
            by_minute.entry(time.minute()).or_default().push(*time);
        }
        by_minute
            .values()
            .map(|times| CronSchedule::expression_for(&weekdays, times))
            .collect()
    }

    fn schedules(&self, cx: &App) -> Result<Vec<RoutineSchedule>, SharedString> {
        let expressions = self.expressions(cx);
        if expressions.is_empty() {
            return Err(t!("agent_ui.routines.modal.no_times"));
        }
        if !self.cron_mode && self.weekdays.iter().all(|on| !on) {
            return Err(t!("agent_ui.routines.modal.no_days"));
        }
        for expression in &expressions {
            CronSchedule::parse(expression)
                .map_err(|error| SharedString::from(format!("{error:#}")))?;
        }
        let prompt = self.prompt.read(cx).text(cx).trim().to_string();
        Ok(expressions
            .into_iter()
            .map(|cron| RoutineSchedule {
                cron,
                prompt: prompt.clone(),
            })
            .collect())
    }

    /// The agent's agenda and events with what the modal changed.
    fn triggers(
        &self,
        agent: &TaskAgent,
        cx: &App,
    ) -> Result<(Vec<RoutineSchedule>, Vec<RoutineEvent>), SharedString> {
        let mut schedules = agent.triggers.schedule.clone();
        let mut events = agent.triggers.events.clone();
        match self.kind {
            ModalKind::Schedule => schedules = self.schedules(cx)?,
            ModalKind::Event => {
                let base = self.base_input.read(cx).text(cx).trim().to_string();
                let event = RoutineEvent {
                    on: self.event_kind,
                    repo: events
                        .iter()
                        .find(|event| event.on == self.event_kind)
                        .and_then(|event| event.repo.clone()),
                    base: (!base.is_empty()).then_some(base),
                    debounce: self.debounce.map(|minutes| format!("{minutes}m")),
                    prompt: self.prompt.read(cx).text(cx).trim().to_string(),
                };
                match events.iter_mut().find(|existing| existing.on == event.on) {
                    Some(existing) => *existing = event,
                    None => events.push(event),
                }
            }
        }
        Ok((schedules, events))
    }

    fn create(&mut self, _: &CreateRoutine, window: &mut Window, cx: &mut Context<Self>) {
        let Some(agent) = self.agent().cloned() else {
            return;
        };
        match self.triggers(&agent, cx) {
            Ok((schedules, events)) => {
                (self.on_save)(&agent, schedules, events, window, cx);
                cx.emit(DismissEvent);
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    fn run_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut agent) = self.agent().cloned() else {
            return;
        };
        let Some(on_run_now) = self.on_run_now.as_ref() else {
            return;
        };
        match self.triggers(&agent, cx) {
            Ok((schedules, events)) => {
                agent.triggers.schedule = schedules;
                agent.triggers.events = events;
                on_run_now(agent, window, cx);
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    fn add_time(&mut self, _: &AddRoutineTime, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.time_input.read(cx).text(cx);
        match parse_time(&text) {
            Some(time) => {
                if !self.times.contains(&time) {
                    self.times.push(time);
                    self.times.sort();
                }
                self.adding_time = false;
                self.error = None;
                self.time_input
                    .update(cx, |editor, cx| editor.set_text("", window, cx));
                window.focus(&self.focus_handle, cx);
            }
            None => {
                self.error = Some(t!(
                    "agent_ui.routines.modal.invalid_time",
                    time = text.trim()
                ));
            }
        }
        cx.notify();
    }

    fn render_section_label(
        text: SharedString,
        trailing: Option<SharedString>,
    ) -> impl IntoElement {
        h_flex()
            .w_full()
            .child(
                Label::new(text)
                    .size(LabelSize::XSmall)
                    .weight(FontWeight::SEMIBOLD)
                    .color(Color::Muted),
            )
            .child(div().flex_1())
            .when_some(trailing, |this, trailing| {
                this.child(
                    Label::new(trailing)
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                )
            })
    }

    fn render_agent_select(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(agent) = self.agent() else {
            return div().into_any_element();
        };
        let trigger = h_flex()
            .w_full()
            .gap_2()
            .child(
                Icon::new(IconName::PullRequest)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(Label::new(agent.name.clone()))
            .child(
                Label::new(format!("/{}", agent.command))
                    .color(Color::Accent)
                    .buffer_font(cx),
            )
            .child(div().flex_1())
            .when(!self.agent_locked, |this| {
                this.child(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
            });
        let field = text_field(false, cx).h(px(34.)).child(trigger);
        if self.agent_locked || self.agents.len() < 2 {
            return field.into_any_element();
        }
        let modal = cx.entity().downgrade();
        let agents: Vec<(usize, String, String)> = self
            .agents
            .iter()
            .enumerate()
            .map(|(index, agent)| (index, agent.name.clone(), agent.command.clone()))
            .collect();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (index, name, command) in &agents {
                let modal = modal.clone();
                let index = *index;
                menu = menu.entry(format!("{name}  /{command}"), None, move |window, cx| {
                    modal
                        .update(cx, |modal, cx| {
                            modal.select_agent(index, window, cx);
                            cx.notify();
                        })
                        .log_err();
                });
            }
            menu
        });
        PopoverMenu::new("routine-agent-menu")
            .full_width(true)
            .menu(move |_, _| Some(menu.clone()))
            .trigger(PopoverTriggerArea::new(field.id("routine-agent")))
            .into_any_element()
    }

    /// A card of "Quando rodar"; without a kind it is still to come.
    fn render_kind(
        &self,
        id: &'static str,
        icon: IconName,
        title: SharedString,
        hint: SharedString,
        kind: Option<ModalKind>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let selected = kind == Some(self.kind);
        v_flex()
            .id(id)
            .flex_1()
            .p_2p5()
            .gap_1()
            .rounded(Radius::Md.rems())
            .border_1()
            .when(selected, |this| {
                this.border_color(colors.border_focused)
                    .bg(colors.element_selected)
            })
            .when(!selected, |this| this.border_color(colors.border_variant))
            .when_some(kind.filter(|_| !selected), |this, kind| {
                this.cursor_pointer()
                    .hover(|this| this.bg(colors.element_hover))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.set_kind(kind, window, cx)),
                    )
            })
            .when(kind.is_none(), |this| {
                this.opacity(0.6)
                    .tooltip(Tooltip::text(t!("agent_ui.routines.modal.kind_later")))
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Icon::new(icon).size(IconSize::Small))
                    .child(Label::new(title).weight(FontWeight::MEDIUM)),
            )
            .child(Label::new(hint).size(LabelSize::XSmall).color(Color::Muted))
            .into_any_element()
    }

    fn render_event_fields(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let modal = cx.entity().downgrade();
        let event_menu = ContextMenu::build(window, cx, {
            let modal = modal.clone();
            move |mut menu, _, _| {
                menu = menu.header(t!("agent_ui.routines.modal.event_source"));
                for kind in RoutineEventKind::ALL {
                    let modal = modal.clone();
                    let label = super::describe_event(kind);
                    if kind == RoutineEventKind::Mention {
                        menu = menu.custom_entry(
                            move |_, _| {
                                Label::new(format!(
                                    "{label} · {}",
                                    t!("agent_ui.routines.modal.soon")
                                ))
                                .color(Color::Disabled)
                                .into_any_element()
                            },
                            |_, _| {},
                        );
                        continue;
                    }
                    menu = menu.entry(label, None, move |window, cx| {
                        modal
                            .update(cx, |modal, cx| modal.set_event_kind(kind, window, cx))
                            .log_err();
                    });
                }
                menu
            }
        });
        let debounce_label: SharedString = match self.debounce {
            Some(minutes) => describe_interval(minutes),
            None => t!("agent_ui.routines.modal.no_wait"),
        };
        let debounce_menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let options = std::iter::once(None).chain(DEBOUNCES.into_iter().map(Some));
            for debounce in options {
                let modal = modal.clone();
                let label: SharedString = match debounce {
                    Some(minutes) => describe_interval(minutes),
                    None => t!("agent_ui.routines.modal.no_wait"),
                };
                menu = menu.entry(label, None, move |_, cx| {
                    modal
                        .update(cx, |modal, cx| {
                            modal.debounce = debounce;
                            cx.notify();
                        })
                        .log_err();
                });
            }
            menu
        });
        let base_focused = self.base_input.focus_handle(cx).is_focused(window);
        let base = self.base_input.read(cx).text(cx).trim().to_string();
        let mut summary = vec![super::describe_event(self.event_kind).to_string()];
        if !base.is_empty() {
            summary.push(t!("agent_ui.routines.modal.on_base", base = base).to_string());
        }
        if let Some(minutes) = self.debounce {
            summary.push(
                t!(
                    "agent_ui.routines.modal.waits",
                    duration = describe_interval(minutes)
                )
                .to_string(),
            );
        }
        let colors = cx.theme().colors();
        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .child(Self::render_section_label(
                        t!("agent_ui.routines.modal.event"),
                        Some(t!("agent_ui.routines.modal.event_repository")),
                    ))
                    .child(
                        PopoverMenu::new("routine-event-menu")
                            .full_width(true)
                            .menu(move |_, _| Some(event_menu.clone()))
                            .trigger(PopoverTriggerArea::new(select_field(
                                "routine-event",
                                super::describe_event(self.event_kind),
                                cx,
                            ))),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_2()
                            .child(Self::render_section_label(
                                t!("agent_ui.routines.modal.base"),
                                None,
                            ))
                            .child(
                                text_field(base_focused, cx)
                                    .child(div().flex_1().child(self.base_input.clone())),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_2()
                            .child(Self::render_section_label(
                                t!("agent_ui.routines.modal.wait"),
                                None,
                            ))
                            .child(
                                ui::DropdownMenu::new(
                                    "routine-debounce",
                                    debounce_label,
                                    debounce_menu,
                                )
                                .full_width(true)
                                .trigger_size(ButtonSize::Default),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .p_2p5()
                    .gap_1()
                    .rounded(Radius::Md.rems())
                    .bg(colors.editor_background)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(t!("agent_ui.routines.modal.listens"))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Placeholder),
                            )
                            .child(Label::new(summary.join(" · ")).size(LabelSize::Small)),
                    )
                    .child(
                        Label::new(t!("agent_ui.routines.modal.poll_hint"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .into_any_element()
    }

    fn render_days(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        h_flex()
            .gap_1p5()
            .children(WEEK.iter().enumerate().map(|(index, day)| {
                let on = self.weekdays[index];
                let letter: String = weekday_name(*day)
                    .chars()
                    .next()
                    .map(|letter| letter.to_uppercase().collect())
                    .unwrap_or_default();
                h_flex()
                    .id(("routine-day", index))
                    .size(px(30.))
                    .justify_center()
                    .rounded(Radius::Md.rems())
                    .border_1()
                    .cursor_pointer()
                    .when(on, |this| {
                        this.border_color(colors.border_focused)
                            .bg(colors.element_selected)
                    })
                    .when(!on, |this| this.border_color(colors.border_variant))
                    .hover(|this| this.bg(colors.element_hover))
                    .child(
                        Label::new(letter)
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM)
                            .color(if on {
                                Color::Default
                            } else {
                                Color::Placeholder
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.weekdays[index] = !this.weekdays[index];
                        this.error = None;
                        cx.notify();
                    }))
            }))
    }

    fn render_times(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let interval_label: SharedString = match self.interval {
            Some(minutes) => describe_interval(minutes),
            None => "—".into(),
        };
        let modal = cx.entity().downgrade();
        let interval_menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let options = std::iter::once(None).chain(INTERVALS.into_iter().map(Some));
            for interval in options {
                let modal = modal.clone();
                let label: SharedString = interval.map_or("—".into(), describe_interval);
                menu = menu.entry(label, None, move |_, cx| {
                    modal
                        .update(cx, |modal, cx| {
                            modal.interval = interval;
                            cx.notify();
                        })
                        .log_err();
                });
            }
            menu
        });
        let times_enabled = self.interval.is_none();
        let time_focused = self.time_input.focus_handle(cx).is_focused(window);
        h_flex()
            .w_full()
            .gap_2()
            .children(self.times.iter().enumerate().map(|(index, time)| {
                text_field(false, cx)
                    .w_auto()
                    .h(px(30.))
                    .gap_2()
                    .when(!times_enabled, |this| this.opacity(0.5))
                    .child(Label::new(time.format("%H:%M").to_string()).buffer_font(cx))
                    .child(
                        IconButton::new(("routine-time-remove", index), IconName::Close)
                            .icon_size(IconSize::XSmall)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if index < this.times.len() {
                                    this.times.remove(index);
                                }
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            }))
            .when(self.adding_time, |this| {
                this.child(
                    div()
                        .key_context("NewRoutineTime")
                        .on_action(cx.listener(Self::add_time))
                        .w(px(80.))
                        .child(
                            text_field(time_focused, cx)
                                .h(px(30.))
                                .child(div().flex_1().child(self.time_input.clone())),
                        ),
                )
            })
            .when(!self.adding_time && times_enabled, |this| {
                this.child(
                    Button::new("routine-add-time", t!("agent_ui.routines.modal.add_time"))
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.adding_time = true;
                            window.focus(&this.time_input.focus_handle(cx), cx);
                            cx.notify();
                        })),
                )
            })
            .child(div().flex_1())
            .child(
                Label::new(t!("agent_ui.routines.modal.every"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                ui::DropdownMenu::new("routine-interval", interval_label, interval_menu)
                    .trigger_size(ButtonSize::Default),
            )
    }

    fn render_preview(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let expressions = self.expressions(cx);
        let now = Local::now().naive_local();
        let mut upcoming: Vec<_> = expressions
            .iter()
            .filter_map(|expression| CronSchedule::parse(expression).ok())
            .flat_map(|cron| cron.upcoming(now, PREVIEW_RUNS))
            .collect();
        upcoming.sort();
        upcoming.dedup();
        upcoming.truncate(PREVIEW_RUNS);
        let upcoming = if upcoming.is_empty() {
            "—".to_string()
        } else {
            upcoming
                .iter()
                .map(|at| super::describe_moment(*at, now))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        let cron_focused = self.cron_input.focus_handle(cx).is_focused(window);
        let colors = cx.theme().colors();
        v_flex()
            .w_full()
            .p_2p5()
            .gap_1p5()
            .rounded(Radius::Md.rems())
            .bg(colors.editor_background)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(t!("agent_ui.routines.modal.upcoming"))
                            .size(LabelSize::XSmall)
                            .color(Color::Placeholder),
                    )
                    .child(Label::new(upcoming).size(LabelSize::Small).buffer_font(cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new("cron")
                            .size(LabelSize::XSmall)
                            .color(Color::Placeholder),
                    )
                    .when(self.cron_mode, |this| {
                        this.child(
                            div().flex_1().child(
                                text_field(cron_focused, cx)
                                    .h(px(26.))
                                    .child(div().flex_1().child(self.cron_input.clone())),
                            ),
                        )
                    })
                    .when(!self.cron_mode, |this| {
                        this.child(
                            Label::new(expressions.join("  ·  "))
                                .size(LabelSize::Small)
                                .color(Color::Warning)
                                .buffer_font(cx),
                        )
                        .child(div().flex_1())
                    })
                    .child(
                        Button::new(
                            "routine-cron-mode",
                            if self.cron_mode {
                                t!("agent_ui.routines.modal.use_fields")
                            } else {
                                t!("agent_ui.routines.modal.write_cron")
                            },
                        )
                        .style(ButtonStyle::Transparent)
                        .color(Color::Accent)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if !this.cron_mode {
                                let expression = this.expressions(cx).join(" ");
                                let expression = expression
                                    .split_whitespace()
                                    .take(5)
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                this.cron_input.update(cx, |editor, cx| {
                                    editor.set_text(expression, window, cx)
                                });
                                window.focus(&this.cron_input.focus_handle(cx), cx);
                            }
                            this.cron_mode = !this.cron_mode;
                            this.error = None;
                            cx.notify();
                        })),
                    ),
            )
    }

    fn limits_note(agent: &TaskAgent) -> SharedString {
        let limits = &agent.limits;
        let mut parts = vec![match limits.workspace {
            RoutineWorkspace::Worktree => t!("agent_ui.routines.modal.note.worktree").to_string(),
            RoutineWorkspace::ReadOnly => t!("agent_ui.routines.modal.note.read_only").to_string(),
        }];
        if let Some(runs) = limits.runs_per_day {
            parts.push(t!("agent_ui.routines.modal.note.runs", count = runs).to_string());
        }
        if let Some(tokens) = limits.tokens_per_day {
            parts.push(
                t!(
                    "agent_ui.routines.modal.note.tokens",
                    count = super::format_tokens(tokens)
                )
                .to_string(),
            );
        }
        t!(
            "agent_ui.routines.modal.note",
            limits = parts.join(", "),
            name = agent.name
        )
    }
}

/// Days and times for an agenda the fields can show: every schedule on the same days, at
/// times of day only.
fn fields_for(schedules: &[RoutineSchedule]) -> Option<([bool; 7], Vec<NaiveTime>)> {
    let mut weekdays: Option<Vec<Weekday>> = None;
    let mut times = Vec::new();
    for schedule in schedules {
        let cron = CronSchedule::parse(&schedule.cron).ok()?;
        let days = cron.weekdays()?;
        if weekdays.as_ref().is_some_and(|existing| *existing != days) {
            return None;
        }
        weekdays = Some(days);
        let schedule_times = cron.times_of_day(8)?;
        // A cron that crosses minutes and hours ("0,30 9,14") isn't a list of times.
        let mut by_minute: BTreeMap<u32, usize> = BTreeMap::new();
        for time in &schedule_times {
            *by_minute.entry(time.minute()).or_default() += 1;
        }
        if by_minute.len() > 1 {
            return None;
        }
        times.extend(schedule_times);
    }
    let weekdays = weekdays?;
    times.sort();
    times.dedup();
    let mut flags = [false; 7];
    for (index, day) in WEEK.iter().enumerate() {
        flags[index] = weekdays.contains(day);
    }
    Some((flags, times))
}

fn parse_time(text: &str) -> Option<NaiveTime> {
    let text = text.trim();
    let (hour, minute) = match text.split_once([':', 'h']) {
        Some((hour, minute)) => (hour, if minute.is_empty() { "0" } else { minute }),
        None => (text, "0"),
    };
    NaiveTime::from_hms_opt(hour.trim().parse().ok()?, minute.trim().parse().ok()?, 0)
}

fn describe_interval(minutes: u32) -> SharedString {
    if minutes < 60 {
        t!("agent_ui.routines.modal.interval_minutes", count = minutes)
    } else {
        t!(
            "agent_ui.routines.modal.interval_hours",
            count = minutes / 60
        )
    }
}

impl EventEmitter<DismissEvent> for ScheduleModal {}

impl Focusable for ScheduleModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ScheduleModal {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Render for ScheduleModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let agent = self.agent().cloned();
        let selected_days = self.selected_weekdays();
        let days_hint = CronSchedule::parse(&CronSchedule::expression_for(&selected_days, &[]))
            .ok()
            .and_then(|cron| cron.describe())
            .and_then(|text| text.split(" · ").next().map(str::to_string))
            .unwrap_or_default();
        let create_binding = KeyBinding::for_action_in(&CreateRoutine, &self.focus_handle, cx);
        let editing = agent.as_ref().is_some_and(|agent| match self.kind {
            ModalKind::Schedule => !agent.triggers.schedule.is_empty(),
            ModalKind::Event => agent
                .triggers
                .events
                .iter()
                .any(|event| event.on == self.event_kind),
        });
        let prompt_focused = self.prompt.focus_handle(cx).is_focused(window);
        modal_surface(cx)
            .key_context("NewRoutine")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::create))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .w(px(560.).min(viewport.width - px(64.)))
            .max_h(viewport.height - px(120.))
            .child(
                h_flex()
                    .px_6()
                    .pt_5()
                    .pb_4()
                    .gap_2()
                    .child(Icon::new(IconName::CountdownTimer).size(IconSize::Small))
                    .child(
                        Headline::new(if editing {
                            t!("agent_ui.routines.modal.edit_title")
                        } else {
                            t!("agent_ui.routines.modal.title")
                        })
                        .size(HeadlineSize::Small),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("routine-modal-close", IconName::Close)
                            .icon_size(IconSize::Small)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
            .child(
                v_flex()
                    .id("routine-modal-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_6()
                    .pb_5()
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_label(
                                t!("agent_ui.routines.modal.agent"),
                                None,
                            ))
                            .child(self.render_agent_select(window, cx)),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_label(
                                t!("agent_ui.routines.modal.when"),
                                None,
                            ))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(self.render_kind(
                                        "routine-kind-schedule",
                                        IconName::Clock,
                                        t!("agent_ui.routines.modal.kind.schedule"),
                                        t!("agent_ui.routines.modal.kind.schedule_hint"),
                                        Some(ModalKind::Schedule),
                                        cx,
                                    ))
                                    .child(self.render_kind(
                                        "routine-kind-event",
                                        IconName::BoltOutlined,
                                        t!("agent_ui.routines.modal.kind.event"),
                                        t!("agent_ui.routines.modal.kind.event_hint"),
                                        Some(ModalKind::Event),
                                        cx,
                                    ))
                                    .child(self.render_kind(
                                        "routine-kind-agent",
                                        IconName::UserGroup,
                                        t!("agent_ui.routines.modal.kind.agent"),
                                        t!("agent_ui.routines.modal.kind.agent_hint"),
                                        None,
                                        cx,
                                    )),
                            ),
                    )
                    .when(self.kind == ModalKind::Event, |this| {
                        this.child(self.render_event_fields(window, cx))
                    })
                    .when(
                        self.kind == ModalKind::Schedule && !self.cron_mode,
                        |this| {
                            this.child(
                                v_flex()
                                    .gap_2()
                                    .child(Self::render_section_label(
                                        t!("agent_ui.routines.modal.days"),
                                        Some(days_hint.into()),
                                    ))
                                    .child(self.render_days(cx)),
                            )
                            .child(
                                v_flex()
                                    .gap_2()
                                    .child(Self::render_section_label(
                                        t!("agent_ui.routines.modal.times"),
                                        Some(t!(
                                            "agent_ui.routines.modal.timezone",
                                            zone = Local::now().format("%:z")
                                        )),
                                    ))
                                    .child(self.render_times(window, cx)),
                            )
                        },
                    )
                    .when(self.kind == ModalKind::Schedule, |this| {
                        this.child(self.render_preview(window, cx))
                    })
                    .child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_label(
                                t!("agent_ui.routines.modal.what"),
                                Some(t!("agent_ui.routines.modal.what_hint")),
                            ))
                            .child(
                                text_field(prompt_focused, cx)
                                    .h_auto()
                                    .min_h(px(80.))
                                    .items_start()
                                    .py_2()
                                    .child(div().flex_1().child(self.prompt.clone())),
                            ),
                    )
                    .when_some(agent.as_ref(), |this, agent| {
                        this.child(info_note(Self::limits_note(agent), cx))
                    })
                    .when_some(self.error.clone(), |this, error| {
                        this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                    }),
            )
            .child(
                modal_footer(cx)
                    .when(self.on_run_now.is_some(), |this| {
                        this.child(
                            Button::new("routine-run-now", t!("agent_ui.routines.modal.test"))
                                .style(ButtonStyle::Transparent)
                                .label_size(LabelSize::Small)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.run_now(window, cx)),
                                ),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        secondary_button(
                            "routine-cancel",
                            None,
                            t!("agent_ui.routines.modal.cancel"),
                            true,
                            cx,
                        )
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        primary_button(
                            "routine-create",
                            None,
                            if editing {
                                t!("agent_ui.routines.modal.save")
                            } else {
                                t!("agent_ui.routines.modal.create")
                            },
                            Some(create_binding),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.create(&CreateRoutine, window, cx)
                        })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(cron: &str) -> RoutineSchedule {
        RoutineSchedule {
            cron: cron.to_string(),
            prompt: String::new(),
        }
    }

    fn time(hour: u32, minute: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(hour, minute, 0).expect("valid time")
    }

    #[test]
    fn test_fields_merge_schedules_on_the_same_days() {
        let (days, times) = fields_for(&[schedule("0 9,14 * * 1-5"), schedule("30 11 * * 1-5")])
            .expect("representable");
        assert_eq!(days, [true, true, true, true, true, false, false]);
        assert_eq!(times, vec![time(9, 0), time(11, 30), time(14, 0)]);
    }

    #[test]
    fn test_fields_reject_crossed_minutes_and_mixed_days() {
        assert!(fields_for(&[schedule("0,30 9,14 * * *")]).is_none());
        assert!(fields_for(&[schedule("0 9 * * 1"), schedule("0 9 * * 2")]).is_none());
        assert!(fields_for(&[schedule("0 9 1 * *")]).is_none());
    }

    #[test]
    fn test_parse_time() {
        assert_eq!(parse_time("9"), Some(time(9, 0)));
        assert_eq!(parse_time("09:30"), Some(time(9, 30)));
        assert_eq!(parse_time("14h"), Some(time(14, 0)));
        assert_eq!(parse_time("14h15"), Some(time(14, 15)));
        assert_eq!(parse_time("25:00"), None);
        assert_eq!(parse_time("abc"), None);
    }
}
