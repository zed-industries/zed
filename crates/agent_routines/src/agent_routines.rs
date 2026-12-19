//! Task agents that run without you: when each one runs next, what each run did, and which
//! routines are paused. The runs are kept across restarts in the key-value store so the Rotinas
//! tab can show the day and what is waiting for you.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, Utc};
use db::kvp::KeyValueStore;
use gpui::{App, AppContext as _, Context, Entity, Global};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use task_agents::{CronSchedule, RoutineEventKind, TaskAgent};
use util::ResultExt as _;

const NAMESPACE: &str = "routine_runs";
const RUNS_KEY: &str = "runs";
const PAUSED_KEY: &str = "paused";
const LAST_TICK_KEY: &str = "last_tick";
const PAUSED_ALL_UNTIL_KEY: &str = "paused_all_until";
const MAX_RUNS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunTrigger {
    Schedule {
        cron: String,
    },
    /// The schedule passed while the app was closed; it ran once on opening.
    Missed {
        cron: String,
    },
    Event {
        event: RoutineEventKind,
        /// What the event was about, e.g. `#182`.
        subject: String,
    },
    /// Another agent asked it a question.
    Agent {
        from: String,
    },
    /// "Rodar agora".
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    /// The run stopped at an action that needs your approval.
    WaitingForYou,
    Succeeded,
    Failed,
    /// The app closed while it was running.
    Interrupted,
    /// A limit or the quiet hours kept it from starting.
    Skipped,
}

impl RunStatus {
    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Running | Self::WaitingForYou)
    }
}

/// An action the run wants to take and you have to approve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutineRun {
    pub id: String,
    pub agent_id: String,
    pub agent_command: String,
    pub agent_name: String,
    pub trigger: RunTrigger,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    /// The Agent thread the run happened in.
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub worktree: Option<PathBuf>,
    /// One line on what it did, for the timeline.
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub pending: Option<PendingApproval>,
    /// Discarded or stopped by you: it ends as failed, but nothing went wrong.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended_by_user: bool,
    /// The scheduled moment or event the run answers, so another window of the same project
    /// doesn't start it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

impl RoutineRun {
    pub fn new(agent: &TaskAgent, trigger: RunTrigger, now: DateTime<Utc>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            agent_id: agent.id.clone(),
            agent_command: agent.command.clone(),
            agent_name: agent.name.clone(),
            trigger,
            started_at: now,
            finished_at: None,
            status: RunStatus::Running,
            thread_id: None,
            worktree: None,
            summary: None,
            error: None,
            tokens: 0,
            pending: None,
            ended_by_user: false,
            slot: None,
        }
    }

    pub fn local_start(&self) -> NaiveDateTime {
        self.started_at.with_timezone(&Local).naive_local()
    }

    /// Runs you started yourself don't count against the routine's daily limits.
    pub fn counts_against_limits(&self) -> bool {
        !matches!(self.trigger, RunTrigger::Manual) && self.status != RunStatus::Skipped
    }
}

/// A scheduled run that hasn't happened yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpcomingRun {
    pub agent_id: String,
    pub agent_name: String,
    pub cron: String,
    pub at: NaiveDateTime,
}

/// The next time the agent runs on its own schedule, across all its schedules. Schedules
/// whose expression doesn't parse are left out; [`schedule_errors`] reports them.
pub fn next_run(agent: &TaskAgent, after: NaiveDateTime) -> Option<NaiveDateTime> {
    agent
        .triggers
        .schedule
        .iter()
        .filter_map(|schedule| CronSchedule::parse(&schedule.cron).ok())
        .filter_map(|cron| cron.next_after(after))
        .min()
}

/// Every scheduled run of the agents from `after` until `until`, in order.
pub fn upcoming_runs(
    agents: &[TaskAgent],
    paused: &BTreeSet<String>,
    after: NaiveDateTime,
    until: NaiveDateTime,
) -> Vec<UpcomingRun> {
    let mut runs = Vec::new();
    for agent in agents {
        if !agent.enabled || paused.contains(&agent.id) {
            continue;
        }
        for schedule in &agent.triggers.schedule {
            let Ok(cron) = CronSchedule::parse(&schedule.cron) else {
                continue;
            };
            let mut cursor = after;
            while let Some(at) = cron.next_after(cursor) {
                if at > until {
                    break;
                }
                runs.push(UpcomingRun {
                    agent_id: agent.id.clone(),
                    agent_name: agent.name.clone(),
                    cron: schedule.cron.clone(),
                    at,
                });
                cursor = at;
            }
        }
    }
    runs.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.agent_id.cmp(&b.agent_id)));
    runs
}

/// Problems in the agent's routine settings, one message each, to show next to the routine.
pub fn schedule_errors(agent: &TaskAgent) -> Vec<String> {
    let mut errors = Vec::new();
    for schedule in &agent.triggers.schedule {
        if let Err(error) = CronSchedule::parse(&schedule.cron) {
            errors.push(format!("{error:#}"));
        }
    }
    for event in &agent.triggers.events {
        if let Err(error) = event.debounce_duration() {
            errors.push(format!("{error:#}"));
        }
    }
    if let Err(error) = agent.limits.quiet_hours() {
        errors.push(format!("{error:#}"));
    }
    errors
}

/// The routines' runs and pause switches, shared by every window.
#[derive(Clone, Default)]
pub struct RoutineStore {
    runs: Vec<RoutineRun>,
    paused: BTreeSet<String>,
    /// "Pausar tudo por 1 h": no routine starts on its own until then.
    paused_all_until: Option<DateTime<Utc>>,
    last_tick: Option<DateTime<Utc>>,
    loaded: bool,
}

struct GlobalRoutineStore(Entity<RoutineStore>);

impl Global for GlobalRoutineStore {}

pub fn init(cx: &mut App) {
    let store = cx.new(|_| RoutineStore::default());
    cx.set_global(GlobalRoutineStore(store.clone()));
    let kvp = KeyValueStore::global(cx);
    cx.spawn(async move |cx| {
        let (runs, paused, last_tick, paused_all_until) = cx
            .background_spawn(async move {
                let scoped = kvp.scoped(NAMESPACE);
                (
                    scoped.read(RUNS_KEY).log_err().flatten(),
                    scoped.read(PAUSED_KEY).log_err().flatten(),
                    scoped.read(LAST_TICK_KEY).log_err().flatten(),
                    scoped.read(PAUSED_ALL_UNTIL_KEY).log_err().flatten(),
                )
            })
            .await;
        let runs: Vec<RoutineRun> = runs
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        let paused: BTreeSet<String> = paused
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        let last_tick: Option<DateTime<Utc>> =
            last_tick.and_then(|json| serde_json::from_str(&json).log_err());
        let paused_all_until: Option<DateTime<Utc>> = paused_all_until
            .and_then(|json| serde_json::from_str::<Option<DateTime<Utc>>>(&json).log_err())
            .flatten();
        store.update(cx, |store, cx| {
            store.paused_all_until = store.paused_all_until.max(paused_all_until);
            store.restore(runs, paused, last_tick, cx)
        });
    })
    .detach();
}

impl RoutineStore {
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalRoutineStore>()
            .map(|global| global.0.clone())
    }

    fn restore(
        &mut self,
        mut runs: Vec<RoutineRun>,
        paused: BTreeSet<String>,
        last_tick: Option<DateTime<Utc>>,
        cx: &mut Context<Self>,
    ) {
        // Nothing survives a restart mid-run: those threads stopped with the app, and so did
        // the confirmations they were waiting on.
        for run in &mut runs {
            if matches!(run.status, RunStatus::Running | RunStatus::WaitingForYou) {
                run.status = RunStatus::Interrupted;
                run.pending = None;
            }
        }
        for run in runs {
            if !self.runs.iter().any(|existing| existing.id == run.id) {
                self.runs.push(run);
            }
        }
        self.runs
            .sort_by_key(|run| std::cmp::Reverse(run.started_at));
        self.paused.extend(paused);
        self.last_tick = self.last_tick.max(last_tick);
        self.loaded = true;
        cx.notify();
    }

    /// Whether the stored runs have been read, so a scheduler doesn't mistake an empty list
    /// for "never ran".
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn runs(&self) -> &[RoutineRun] {
        &self.runs
    }

    pub fn run(&self, id: &str) -> Option<&RoutineRun> {
        self.runs.iter().find(|run| run.id == id)
    }

    pub fn waiting_for_you(&self) -> impl Iterator<Item = &RoutineRun> {
        self.runs
            .iter()
            .filter(|run| run.status == RunStatus::WaitingForYou)
    }

    pub fn running(&self) -> impl Iterator<Item = &RoutineRun> {
        self.runs
            .iter()
            .filter(|run| run.status == RunStatus::Running)
    }

    /// Runs that started on the given local day, oldest first.
    pub fn runs_on(&self, day: NaiveDate) -> Vec<&RoutineRun> {
        let mut runs: Vec<&RoutineRun> = self
            .runs
            .iter()
            .filter(|run| run.local_start().date() == day)
            .collect();
        runs.sort_by_key(|run| run.started_at);
        runs
    }

    pub fn has_slot(&self, slot: &str) -> bool {
        self.runs
            .iter()
            .any(|run| run.slot.as_deref() == Some(slot))
    }

    pub fn last_run(&self, agent_id: &str) -> Option<&RoutineRun> {
        self.runs.iter().find(|run| run.agent_id == agent_id)
    }

    /// Runs and tokens the agent has spent on its own today.
    pub fn usage_on(&self, agent_id: &str, day: NaiveDate) -> (u32, u64) {
        self.runs_on(day)
            .into_iter()
            .filter(|run| run.agent_id == agent_id && run.counts_against_limits())
            .fold((0, 0), |(runs, tokens), run| {
                (runs + 1, tokens + run.tokens)
            })
    }

    pub fn is_paused(&self, agent_id: &str) -> bool {
        self.paused.contains(agent_id) || self.paused_all_until().is_some()
    }

    /// Until when every routine is paused, while that is still ahead.
    pub fn paused_all_until(&self) -> Option<DateTime<Utc>> {
        self.paused_all_until.filter(|until| *until > Utc::now())
    }

    pub fn pause_all_until(&mut self, until: Option<DateTime<Utc>>, cx: &mut Context<Self>) {
        self.paused_all_until = until;
        match serde_json::to_string(&until) {
            Ok(json) => self.write(PAUSED_ALL_UNTIL_KEY, json, cx),
            Err(error) => log::error!("failed to serialize the routines' pause: {error:#}"),
        }
        cx.notify();
    }

    /// Whether the thread is one a routine ran, so finishing it isn't worth a notification.
    pub fn is_routine_thread(&self, thread_id: &str) -> bool {
        self.runs
            .iter()
            .any(|run| run.thread_id.as_deref() == Some(thread_id))
    }

    pub fn paused(&self) -> &BTreeSet<String> {
        &self.paused
    }

    pub fn set_paused(&mut self, agent_id: &str, paused: bool, cx: &mut Context<Self>) {
        let changed = if paused {
            self.paused.insert(agent_id.to_string())
        } else {
            self.paused.remove(agent_id)
        };
        if changed {
            self.persist_paused(cx);
            cx.notify();
        }
    }

    pub fn last_tick(&self) -> Option<DateTime<Utc>> {
        self.last_tick
    }

    pub fn set_last_tick(&mut self, tick: DateTime<Utc>, cx: &mut Context<Self>) {
        self.last_tick = Some(tick);
        match serde_json::to_string(&tick) {
            Ok(json) => self.write(LAST_TICK_KEY, json, cx),
            Err(error) => log::error!("failed to serialize the routines' last tick: {error:#}"),
        }
    }

    /// Adds the run, newest first, and returns its id.
    pub fn start_run(&mut self, run: RoutineRun, cx: &mut Context<Self>) -> String {
        let id = run.id.clone();
        self.runs.insert(0, run);
        self.runs.truncate(MAX_RUNS);
        self.persist_runs(cx);
        cx.notify();
        id
    }

    pub fn update_run(
        &mut self,
        id: &str,
        update: impl FnOnce(&mut RoutineRun),
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.runs.iter_mut().find(|run| run.id == id) else {
            log::warn!("routine run {id} is gone; dropping its update");
            return;
        };
        update(run);
        if run.status.is_finished() && run.finished_at.is_none() {
            run.finished_at = Some(Utc::now());
        }
        self.persist_runs(cx);
        cx.notify();
    }

    pub fn forget_run(&mut self, id: &str, cx: &mut Context<Self>) {
        self.runs.retain(|run| run.id != id);
        self.persist_runs(cx);
        cx.notify();
    }

    fn persist_runs(&self, cx: &mut Context<Self>) {
        match serde_json::to_string(&self.runs) {
            Ok(json) => self.write(RUNS_KEY, json, cx),
            Err(error) => log::error!("failed to serialize routine runs: {error:#}"),
        }
    }

    fn persist_paused(&self, cx: &mut Context<Self>) {
        match serde_json::to_string(&self.paused) {
            Ok(json) => self.write(PAUSED_KEY, json, cx),
            Err(error) => log::error!("failed to serialize paused routines: {error:#}"),
        }
    }

    fn write(&self, key: &'static str, json: String, cx: &mut Context<Self>) {
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(async move {
            kvp.scoped(NAMESPACE)
                .write(key.to_string(), json)
                .await
                .log_err();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use task_agents::{TaskAgentSource, parse_task_agent};

    fn agent(id: &str, frontmatter: &str) -> TaskAgent {
        parse_task_agent(
            Path::new(&format!("/app/.asylum/agents/{id}.md")),
            &format!("---\nname: {id}\n{frontmatter}---\nFaz."),
            TaskAgentSource::Personal,
        )
        .expect("agent should parse")
    }

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").expect("valid time")
    }

    #[test]
    fn test_upcoming_runs_merge_agents_and_skip_paused() {
        let revisar = agent(
            "revisar",
            "triggers:\n  schedule:\n    - cron: \"0 9,14 * * 1-5\"\n",
        );
        let resumo = agent(
            "resumo",
            "triggers:\n  schedule:\n    - cron: \"0 18 * * 1-5\"\n",
        );
        let broken = agent("quebrado", "triggers:\n  schedule:\n    - cron: \"nope\"\n");
        let agents = vec![revisar, resumo, broken.clone()];

        let runs = upcoming_runs(
            &agents,
            &BTreeSet::new(),
            at("2026-12-17 10:00"),
            at("2026-12-17 23:59"),
        );
        let summary: Vec<(String, NaiveDateTime)> = runs
            .iter()
            .map(|run| (run.agent_id.clone(), run.at))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("revisar".to_string(), at("2026-12-17 14:00")),
                ("resumo".to_string(), at("2026-12-17 18:00")),
            ]
        );

        let paused = BTreeSet::from(["revisar".to_string()]);
        let runs = upcoming_runs(
            &agents,
            &paused,
            at("2026-12-17 10:00"),
            at("2026-12-17 23:59"),
        );
        assert_eq!(runs.len(), 1);

        assert_eq!(schedule_errors(&broken).len(), 1);
        assert_eq!(
            next_run(&agents[0], at("2026-12-17 14:00")),
            Some(at("2026-12-18 09:00"))
        );
        assert_eq!(next_run(&broken, at("2026-12-17 14:00")), None);
    }

    #[gpui::test]
    fn test_usage_counts_only_runs_without_you(cx: &mut gpui::TestAppContext) {
        let revisar = agent("revisar", "");
        let store = cx.new(|_| RoutineStore::default());
        let now = Utc::now();
        let today = now.with_timezone(&Local).date_naive();
        store.update(cx, |store, cx| {
            let mut scheduled = RoutineRun::new(
                &revisar,
                RunTrigger::Schedule {
                    cron: "0 9 * * *".into(),
                },
                now,
            );
            scheduled.tokens = 40_000;
            store.start_run(scheduled, cx);
            let mut manual = RoutineRun::new(&revisar, RunTrigger::Manual, now);
            manual.tokens = 90_000;
            store.start_run(manual, cx);
            assert_eq!(store.usage_on("revisar", today), (1, 40_000));
            assert_eq!(store.running().count(), 2);
        });
    }

    #[gpui::test]
    fn test_restore_marks_running_runs_interrupted(cx: &mut gpui::TestAppContext) {
        let revisar = agent("revisar", "");
        let store = cx.new(|_| RoutineStore::default());
        store.update(cx, |store, cx| {
            let run = RoutineRun::new(&revisar, RunTrigger::Manual, Utc::now());
            let id = run.id.clone();
            store.restore(vec![run], BTreeSet::from(["revisar".to_string()]), None, cx);
            assert!(store.is_loaded());
            assert!(store.is_paused("revisar"));
            let restored = store.run(&id).expect("restored");
            assert_eq!(restored.status, RunStatus::Interrupted);
        });
    }

    #[gpui::test]
    fn test_waiting_runs_are_interrupted_and_pause_all_expires(cx: &mut gpui::TestAppContext) {
        let revisar = agent("revisar", "");
        let store = cx.new(|_| RoutineStore::default());
        store.update(cx, |store, cx| {
            let mut run = RoutineRun::new(&revisar, RunTrigger::Manual, Utc::now());
            run.status = RunStatus::WaitingForYou;
            run.pending = Some(PendingApproval {
                title: "Postar review no #12".to_string(),
                detail: String::new(),
            });
            run.thread_id = Some("thread".to_string());
            let id = run.id.clone();
            store.restore(vec![run], BTreeSet::new(), None, cx);
            let restored = store.run(&id).expect("restored");
            assert_eq!(restored.status, RunStatus::Interrupted);
            assert!(restored.pending.is_none());
            assert!(store.is_routine_thread("thread"));
            assert_eq!(store.waiting_for_you().count(), 0);

            assert!(!store.is_paused("revisar"));
            store.pause_all_until(Some(Utc::now() + chrono::Duration::hours(1)), cx);
            assert!(store.is_paused("revisar"));
            store.pause_all_until(Some(Utc::now() - chrono::Duration::minutes(1)), cx);
            assert!(store.paused_all_until().is_none());
            assert!(!store.is_paused("revisar"));
        });
    }
}
