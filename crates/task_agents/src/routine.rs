use anyhow::{Context as _, Result, bail};
use chrono::{
    Datelike as _, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike as _, Weekday,
};
use i18n::t;
use serde::{Deserialize, Deserializer, Serialize};

/// A time-based trigger: the agent runs on its own whenever `cron` matches, in local time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineSchedule {
    /// Five fields: minute, hour, day of month, month, day of week.
    pub cron: String,
    /// Sent as the request of each run, after the agent's own instructions.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineEventKind {
    /// Someone asked for your review on a pull request.
    PrReviewRequested,
    /// A pull request was opened or got new commits.
    PrUpdated,
    /// A comment on a pull request mentions you.
    Mention,
    /// A CI run failed on the watched branch.
    CiFailed,
    TagCreated,
}

impl RoutineEventKind {
    pub const ALL: [RoutineEventKind; 5] = [
        RoutineEventKind::PrReviewRequested,
        RoutineEventKind::PrUpdated,
        RoutineEventKind::Mention,
        RoutineEventKind::CiFailed,
        RoutineEventKind::TagCreated,
    ];
}

/// An event-based trigger: the agent runs when something happens in the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineEvent {
    pub on: RoutineEventKind,
    /// The repository's name; empty means every repository of the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Only pull requests into this branch, or CI runs on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// How long to wait after the last change before running, e.g. `10m`, so a pull request
    /// still being pushed to isn't reviewed half done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debounce: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt: String,
}

impl RoutineEvent {
    pub fn debounce_duration(&self) -> Result<Option<Duration>> {
        self.debounce.as_deref().map(parse_duration).transpose()
    }
}

/// Where a run without you works.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineWorkspace {
    /// A git worktree of its own, so your branch never changes under you.
    #[default]
    Worktree,
    /// The project as it is, with the agent's writing tools turned off.
    ReadOnly,
}

/// What to do with runs the schedule had while the app was closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedRuns {
    Skip,
    /// One run on opening, however many were missed.
    #[default]
    RunOnce,
}

/// What a run without you may do. Runs you start yourself ignore these.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineLimits {
    #[serde(rename = "where", default, skip_serializing_if = "is_default")]
    pub workspace: RoutineWorkspace,
    /// The folder name of the repository the worktree is made from, for a project whose root
    /// holds several repositories instead of being one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_per_day: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_token_count"
    )]
    pub tokens_per_day: Option<u64>,
    /// When scheduled runs are skipped and events wait, e.g. `19:00-08:00, sat, sun`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub missed: MissedRuns,
    /// Turns the agent may spend answering one question from another agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_turns: Option<u32>,
    /// Actions that wait for your approval on top of [`ALWAYS_ASK_BEFORE`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask_before: Vec<String>,
}

/// Actions a run without you never takes on its own, whatever the agent's file says.
pub const ALWAYS_ASK_BEFORE: &[&str] = &["post_review", "open_pr", "push", "move_task", "slack"];

pub const DEFAULT_ASK_TURNS: u32 = 3;

impl RoutineLimits {
    pub fn quiet_hours(&self) -> Result<Option<QuietHours>> {
        self.quiet.as_deref().map(QuietHours::parse).transpose()
    }

    pub fn ask_turns(&self) -> u32 {
        self.ask_turns.unwrap_or(DEFAULT_ASK_TURNS)
    }

    pub fn ask_before(&self) -> Vec<String> {
        let mut actions: Vec<String> = ALWAYS_ASK_BEFORE.iter().map(|a| a.to_string()).collect();
        for action in &self.ask_before {
            if !actions.contains(action) {
                actions.push(action.clone());
            }
        }
        actions
    }
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Accepts `300000`, `300k` or `1.5m`.
fn deserialize_token_count<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Count {
        Number(u64),
        Text(String),
    }
    match Option::<Count>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Count::Number(number)) => Ok(Some(number)),
        Some(Count::Text(text)) => parse_token_count(&text)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

pub fn parse_token_count(text: &str) -> Result<u64> {
    let text = text.trim().to_ascii_lowercase().replace('_', "");
    let (number, multiplier) = if let Some(number) = text.strip_suffix('k') {
        (number, 1_000.0)
    } else if let Some(number) = text.strip_suffix('m') {
        (number, 1_000_000.0)
    } else {
        (text.as_str(), 1.0)
    };
    let value: f64 = number
        .trim()
        .parse()
        .with_context(|| t!("task_agents.routine.invalid_tokens", value = text).to_string())?;
    if value < 0.0 {
        bail!(t!("task_agents.routine.invalid_tokens", value = text).to_string());
    }
    Ok((value * multiplier).round() as u64)
}

/// `30s`, `10m`, `2h` or `1d`.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let invalid = || t!("task_agents.routine.invalid_duration", value = text).to_string();
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .with_context(invalid)?;
    let (number, unit) = text.split_at(split);
    let number: i64 = number.parse().with_context(invalid)?;
    match unit.trim() {
        "s" => Ok(Duration::seconds(number)),
        "m" | "min" => Ok(Duration::minutes(number)),
        "h" => Ok(Duration::hours(number)),
        "d" => Ok(Duration::days(number)),
        _ => bail!(invalid()),
    }
}

/// A parsed cron expression. Standard five-field syntax: lists (`1,3`), ranges (`1-5`), steps
/// (`*/15`, `0-30/10`), and English day and month names (`mon-fri`, `jan`). As in cron, when
/// both the day of month and the day of week are restricted, either one matching is enough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: u64,
    hours: u32,
    days_of_month: u32,
    months: u16,
    days_of_week: u8,
    day_of_month_restricted: bool,
    day_of_week_restricted: bool,
}

const WEEKDAY_NAMES: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const MONTH_NAMES: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

impl CronSchedule {
    pub fn parse(expression: &str) -> Result<Self> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            bail!(t!("task_agents.routine.cron_fields", expression = expression).to_string());
        }
        let minutes = parse_field(fields[0], 0, 59, &[])?;
        let hours = parse_field(fields[1], 0, 23, &[])?;
        let days_of_month = parse_field(fields[2], 1, 31, &[])?;
        let months = parse_field(fields[3], 1, 12, &MONTH_NAMES)?;
        // 7 is Sunday too.
        let mut days_of_week = parse_field(fields[4], 0, 7, &WEEKDAY_NAMES)?;
        if days_of_week & (1 << 7) != 0 {
            days_of_week = (days_of_week | 1) & !(1 << 7);
        }
        Ok(Self {
            minutes,
            hours: hours as u32,
            days_of_month: days_of_month as u32,
            months: months as u16,
            days_of_week: days_of_week as u8,
            day_of_month_restricted: fields[2] != "*",
            day_of_week_restricted: fields[4] != "*",
        })
    }

    fn matches_day(&self, date: NaiveDate) -> bool {
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let day_of_month = self.days_of_month & (1 << date.day()) != 0;
        let day_of_week = self.days_of_week & (1 << date.weekday().num_days_from_sunday()) != 0;
        match (self.day_of_month_restricted, self.day_of_week_restricted) {
            (true, true) => day_of_month || day_of_week,
            (true, false) => day_of_month,
            (false, true) => day_of_week,
            (false, false) => true,
        }
    }

    pub fn matches(&self, time: NaiveDateTime) -> bool {
        self.matches_day(time.date())
            && self.hours & (1 << time.hour()) != 0
            && self.minutes & (1 << time.minute()) != 0
    }

    /// The first matching minute strictly after `after`, looking up to five years ahead.
    pub fn next_after(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let start = after.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
        let limit = start + Duration::days(366 * 5);
        let mut time = start;
        while time < limit {
            if !self.matches_day(time.date()) {
                time = time.date().succ_opt()?.and_time(NaiveTime::MIN);
                continue;
            }
            if self.hours & (1 << time.hour()) == 0 {
                time = time.with_minute(0)? + Duration::hours(1);
                continue;
            }
            if self.minutes & (1 << time.minute()) == 0 {
                time += Duration::minutes(1);
                continue;
            }
            return Some(time);
        }
        None
    }

    /// The next `count` runs after `after`.
    pub fn upcoming(&self, after: NaiveDateTime, count: usize) -> Vec<NaiveDateTime> {
        let mut times = Vec::with_capacity(count);
        let mut cursor = after;
        while times.len() < count {
            let Some(next) = self.next_after(cursor) else {
                break;
            };
            times.push(next);
            cursor = next;
        }
        times
    }

    /// The days of the week it runs on, Monday first, when the day of month and the month
    /// are unrestricted; `None` for schedules that depend on the date.
    pub fn weekdays(&self) -> Option<Vec<Weekday>> {
        if self.day_of_month_restricted || self.months & 0b1_1111_1111_1110 != 0b1_1111_1111_1110 {
            return None;
        }
        Some(
            [
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
                Weekday::Sat,
                Weekday::Sun,
            ]
            .into_iter()
            .filter(|day| self.days_of_week & (1 << day.num_days_from_sunday()) != 0)
            .collect(),
        )
    }

    /// The times of day it runs at, when there are few enough to list.
    pub fn times_of_day(&self, max: usize) -> Option<Vec<NaiveTime>> {
        let hours = (0..24).filter(|hour| self.hours & (1 << hour) != 0);
        let minutes: Vec<u32> = (0..60)
            .filter(|minute| self.minutes & (1 << minute) != 0)
            .collect();
        let mut times = Vec::new();
        for hour in hours {
            for minute in &minutes {
                times.push(NaiveTime::from_hms_opt(hour, *minute, 0)?);
                if times.len() > max {
                    return None;
                }
            }
        }
        Some(times)
    }

    /// A short phrase for the schedule, e.g. "dias úteis · 09:00 e 14:00"; `None` when only
    /// the expression says it.
    pub fn describe(&self) -> Option<String> {
        let weekdays = self.weekdays()?;
        let times = self.times_of_day(4)?;
        let days = describe_weekdays(&weekdays)?;
        let times: Vec<String> = times
            .iter()
            .map(|time| time.format("%H:%M").to_string())
            .collect();
        let times = match times.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => t!(
                "task_agents.routine.times_and",
                list = rest.join(", "),
                last = last
            )
            .to_string(),
            None => return None,
        };
        Some(format!("{days} · {times}"))
    }

    /// A cron expression for the given days at the given times. Days are a set; an empty one
    /// means every day.
    pub fn expression_for(weekdays: &[Weekday], times: &[NaiveTime]) -> String {
        let mut minutes: Vec<u32> = times.iter().map(|time| time.minute()).collect();
        minutes.sort_unstable();
        minutes.dedup();
        let mut hours: Vec<u32> = times.iter().map(|time| time.hour()).collect();
        hours.sort_unstable();
        hours.dedup();
        let join = |values: &[u32]| {
            values
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut days: Vec<u32> = weekdays
            .iter()
            .map(|day| day.num_days_from_sunday())
            .collect();
        days.sort_unstable();
        days.dedup();
        let days = match days.as_slice() {
            [] | [0, 1, 2, 3, 4, 5, 6] => "*".to_string(),
            [1, 2, 3, 4, 5] => "1-5".to_string(),
            days => join(days),
        };
        let minutes = if minutes.is_empty() {
            "0".to_string()
        } else {
            join(&minutes)
        };
        let hours = if hours.is_empty() {
            "9".to_string()
        } else {
            join(&hours)
        };
        format!("{minutes} {hours} * * {days}")
    }
}

fn describe_weekdays(weekdays: &[Weekday]) -> Option<String> {
    use Weekday::*;
    let text = match weekdays {
        [Mon, Tue, Wed, Thu, Fri, Sat, Sun] => t!("task_agents.routine.every_day"),
        [Mon, Tue, Wed, Thu, Fri] => t!("task_agents.routine.weekdays"),
        [Sat, Sun] => t!("task_agents.routine.weekends"),
        [] => return None,
        days => {
            let names: Vec<String> = days.iter().map(|day| weekday_name(*day)).collect();
            return Some(names.join(", "));
        }
    };
    Some(text.to_string())
}

pub fn weekday_name(day: Weekday) -> String {
    match day {
        Weekday::Mon => t!("task_agents.routine.day.mon"),
        Weekday::Tue => t!("task_agents.routine.day.tue"),
        Weekday::Wed => t!("task_agents.routine.day.wed"),
        Weekday::Thu => t!("task_agents.routine.day.thu"),
        Weekday::Fri => t!("task_agents.routine.day.fri"),
        Weekday::Sat => t!("task_agents.routine.day.sat"),
        Weekday::Sun => t!("task_agents.routine.day.sun"),
    }
    .to_string()
}

fn parse_value(text: &str, min: u32, max: u32, names: &[&str]) -> Result<u32> {
    let lower = text.to_ascii_lowercase();
    let value = match names.iter().position(|name| *name == lower) {
        Some(index) if names.len() == 12 => index as u32 + 1,
        Some(index) => index as u32,
        None => lower
            .parse()
            .with_context(|| t!("task_agents.routine.cron_value", value = text).to_string())?,
    };
    if value < min || value > max {
        bail!(
            t!(
                "task_agents.routine.cron_range",
                value = value,
                min = min,
                max = max
            )
            .to_string()
        );
    }
    Ok(value)
}

fn parse_field(field: &str, min: u32, max: u32, names: &[&str]) -> Result<u64> {
    let mut bits = 0u64;
    for item in field.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step.parse().with_context(|| {
                    t!("task_agents.routine.cron_value", value = step).to_string()
                })?;
                if step == 0 {
                    bail!(t!("task_agents.routine.cron_value", value = item).to_string());
                }
                (range, step)
            }
            None => (item, 1),
        };
        let (start, end) = if range == "*" {
            (min, max)
        } else if let Some((start, end)) = range.split_once('-') {
            (
                parse_value(start, min, max, names)?,
                parse_value(end, min, max, names)?,
            )
        } else {
            let value = parse_value(range, min, max, names)?;
            // `5/15` means from 5 to the end, every 15.
            (value, if item.contains('/') { max } else { value })
        };
        if start > end {
            bail!(t!("task_agents.routine.cron_value", value = item).to_string());
        }
        let mut value = start;
        while value <= end {
            bits |= 1 << value;
            value += step;
        }
    }
    Ok(bits)
}

/// Hours of the day and whole days when routines stay silent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuietHours {
    /// From and until; `until` before `from` crosses midnight.
    pub window: Option<(NaiveTime, NaiveTime)>,
    pub days: Vec<Weekday>,
}

impl QuietHours {
    /// `19:00-08:00, sat, sun`: an optional window and any number of English day names.
    pub fn parse(text: &str) -> Result<Self> {
        let mut window = None;
        let mut days = Vec::new();
        for part in text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            if let Some((from, until)) = part.split_once('-')
                && from.contains(':')
            {
                let parse = |value: &str| {
                    NaiveTime::parse_from_str(value.trim(), "%H:%M").with_context(|| {
                        t!("task_agents.routine.invalid_quiet", value = part).to_string()
                    })
                };
                window = Some((parse(from)?, parse(until)?));
            } else {
                let index = WEEKDAY_NAMES
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case(part))
                    .with_context(|| {
                        t!("task_agents.routine.invalid_quiet", value = part).to_string()
                    })?;
                days.push(Weekday::try_from(((index + 6) % 7) as u8)?);
            }
        }
        Ok(Self { window, days })
    }

    pub fn contains(&self, time: NaiveDateTime) -> bool {
        if self.days.contains(&time.weekday()) {
            return true;
        }
        let Some((from, until)) = self.window else {
            return false;
        };
        let clock = time.time();
        if from <= until {
            clock >= from && clock < until
        } else {
            clock >= from || clock < until
        }
    }

    /// The first moment at or after `time` outside the quiet hours.
    pub fn end_after(&self, time: NaiveDateTime) -> NaiveDateTime {
        let mut cursor = time;
        for _ in 0..(8 * 24 * 60) {
            if !self.contains(cursor) {
                return cursor;
            }
            cursor += Duration::minutes(1);
        }
        cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn test_cron_next_after_weekdays() {
        let cron = CronSchedule::parse("0 9,14 * * 1-5").unwrap();
        // 2026-12-17 is a Thursday.
        assert_eq!(
            cron.next_after(at("2026-12-17 10:30")),
            Some(at("2026-12-17 14:00"))
        );
        assert_eq!(
            cron.next_after(at("2026-12-17 14:00")),
            Some(at("2026-12-18 09:00"))
        );
        assert_eq!(
            cron.next_after(at("2026-12-18 15:00")),
            Some(at("2026-12-21 09:00"))
        );
        assert_eq!(
            cron.upcoming(at("2026-12-17 10:30"), 3),
            vec![
                at("2026-12-17 14:00"),
                at("2026-12-18 09:00"),
                at("2026-12-18 14:00")
            ]
        );
    }

    #[test]
    fn test_cron_steps_names_and_sunday_seven() {
        let cron = CronSchedule::parse("*/15 8-10 * jan-mar sun").unwrap();
        assert_eq!(
            cron.next_after(at("2027-01-01 00:00")),
            Some(at("2027-01-03 08:00"))
        );
        assert_eq!(
            cron.next_after(at("2027-01-03 08:50")),
            Some(at("2027-01-03 09:00"))
        );
        let seven = CronSchedule::parse("0 0 * * 7").unwrap();
        assert_eq!(seven, CronSchedule::parse("0 0 * * 0").unwrap());
        let offset = CronSchedule::parse("5/20 * * * *").unwrap();
        assert_eq!(
            offset.next_after(at("2027-01-01 00:06")),
            Some(at("2027-01-01 00:25"))
        );
    }

    #[test]
    fn test_cron_day_of_month_or_week() {
        // Either the 1st or any Monday.
        let cron = CronSchedule::parse("0 12 1 * mon").unwrap();
        assert!(cron.matches(at("2026-12-01 12:00")));
        assert!(cron.matches(at("2026-12-21 12:00")));
        assert!(!cron.matches(at("2026-12-22 12:00")));
    }

    #[test]
    fn test_cron_rejects_bad_expressions() {
        for expression in [
            "",
            "0 9 * *",
            "60 9 * * *",
            "0 24 * * *",
            "*/0 * * * *",
            "0 9 * * xyz",
            "5-1 * * * *",
        ] {
            assert!(CronSchedule::parse(expression).is_err(), "{expression}");
        }
    }

    #[test]
    fn test_cron_describe_and_expression_round_trip() {
        let cron = CronSchedule::parse("0 9,14 * * 1-5").unwrap();
        assert_eq!(
            cron.weekdays().unwrap(),
            vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri
            ]
        );
        let times = cron.times_of_day(4).unwrap();
        assert_eq!(times.len(), 2);
        let expression = CronSchedule::expression_for(&cron.weekdays().unwrap(), &times);
        assert_eq!(expression, "0 9,14 * * 1-5");
        assert_eq!(
            CronSchedule::expression_for(
                &[Weekday::Sat, Weekday::Mon],
                &[NaiveTime::from_hms_opt(8, 30, 0).unwrap()]
            ),
            "30 8 * * 1,6"
        );
        assert!(
            CronSchedule::parse("0 9 1 * *")
                .unwrap()
                .weekdays()
                .is_none()
        );
        assert!(
            CronSchedule::parse("*/5 * * * *")
                .unwrap()
                .times_of_day(4)
                .is_none()
        );
    }

    #[test]
    fn test_quiet_hours() {
        let quiet = QuietHours::parse("19:00-08:00, sat, sun").unwrap();
        assert!(quiet.contains(at("2026-12-17 19:30")));
        assert!(quiet.contains(at("2026-12-17 07:59")));
        assert!(!quiet.contains(at("2026-12-17 08:00")));
        assert!(quiet.contains(at("2026-12-19 12:00")));
        assert_eq!(
            quiet.end_after(at("2026-12-18 20:00")),
            at("2026-12-21 08:00")
        );
        let daytime = QuietHours::parse("12:00-13:00").unwrap();
        assert!(daytime.contains(at("2026-12-17 12:30")));
        assert!(!daytime.contains(at("2026-12-17 13:00")));
        assert!(QuietHours::parse("someday").is_err());
    }

    #[test]
    fn test_tokens_and_durations() {
        assert_eq!(parse_token_count("300k").unwrap(), 300_000);
        assert_eq!(parse_token_count("1.5m").unwrap(), 1_500_000);
        assert_eq!(parse_token_count("42").unwrap(), 42);
        assert!(parse_token_count("lots").is_err());
        assert_eq!(parse_duration("10m").unwrap(), Duration::minutes(10));
        assert_eq!(parse_duration("2h").unwrap(), Duration::hours(2));
        assert!(parse_duration("soon").is_err());
        assert!(parse_duration("10").is_err());
    }

    #[test]
    fn test_ask_before_always_includes_defaults() {
        let limits = RoutineLimits {
            ask_before: vec!["push".into(), "deploy".into()],
            ..Default::default()
        };
        let actions = limits.ask_before();
        assert_eq!(actions.iter().filter(|action| *action == "push").count(), 1);
        assert!(actions.contains(&"deploy".to_string()));
        assert!(actions.contains(&"post_review".to_string()));
    }
}
