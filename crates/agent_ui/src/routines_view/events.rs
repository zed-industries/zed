//! What happened in the project's repository since the routines started watching it, as events
//! a routine's `triggers.events` can answer.

use chrono::{DateTime, Utc};
use repo_hosting::api::{Pipeline, PipelineState, PullRequest, RemoteRepository};
use task_agents::{RoutineEvent, RoutineEventKind};

/// The repository as one poll saw it.
#[derive(Default)]
pub struct RepositorySnapshot {
    pub pull_requests: Vec<PullRequest>,
    pub pipelines: Vec<Pipeline>,
    /// Tags that appeared since watching started.
    pub new_tags: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DetectedEvent {
    pub kind: RoutineEventKind,
    /// "#128" or the tag, for the timeline.
    pub subject: String,
    /// Stays the same while the event is the same, so it runs once.
    pub key: String,
    /// What the agent is told about it.
    pub context: String,
}

/// The events one routine answers in `snapshot`. `watching_since` keeps what happened before
/// the routines were watching from starting runs; a pull request waiting for your review
/// starts one whenever it was asked.
pub fn detect(
    event: &RoutineEvent,
    repository: &RemoteRepository,
    snapshot: &RepositorySnapshot,
    me: &str,
    watching_since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<DetectedEvent> {
    if !repository_matches(event.repo.as_deref(), repository) {
        return Vec::new();
    }
    let debounce = event.debounce_duration().ok().flatten().unwrap_or_default();
    let settled = |at: Option<DateTime<Utc>>| at.is_none_or(|at| at + debounce <= now);
    let on_base = |branch: &str| event.base.as_deref().is_none_or(|base| base == branch);
    let open_pull_requests = snapshot
        .pull_requests
        .iter()
        .filter(|pull_request| !pull_request.draft && on_base(&pull_request.destination_branch));
    match event.on {
        RoutineEventKind::PrReviewRequested => open_pull_requests
            .filter(|pull_request| pull_request.awaits_review_from(me))
            .filter(|pull_request| settled(pull_request.updated_at))
            .map(|pull_request| DetectedEvent {
                kind: event.on,
                subject: format!("#{}", pull_request.number),
                key: format!("review:{}", pull_request.number),
                context: pull_request_context(pull_request),
            })
            .collect(),
        RoutineEventKind::PrUpdated => open_pull_requests
            .filter(|pull_request| pull_request.author.id != me)
            .filter_map(|pull_request| {
                let updated_at = pull_request.updated_at?;
                (updated_at > watching_since && settled(Some(updated_at))).then(|| DetectedEvent {
                    kind: event.on,
                    subject: format!("#{}", pull_request.number),
                    key: format!("pr:{}@{}", pull_request.number, updated_at.timestamp()),
                    context: pull_request_context(pull_request),
                })
            })
            .collect(),
        RoutineEventKind::CiFailed => snapshot
            .pipelines
            .iter()
            .filter(|pipeline| pipeline.state == PipelineState::Failed)
            .filter(|pipeline| {
                pipeline
                    .created_at
                    .is_some_and(|created_at| created_at > watching_since)
            })
            .filter(|pipeline| {
                let branch = match pipeline.pull_request {
                    Some(number) => snapshot
                        .pull_requests
                        .iter()
                        .find(|pull_request| pull_request.number == number)
                        .map(|pull_request| pull_request.destination_branch.as_str()),
                    None => pipeline.ref_name.as_deref(),
                };
                event.base.is_none() || branch.is_some_and(on_base)
            })
            .map(|pipeline| {
                let subject = match (pipeline.pull_request, &pipeline.ref_name) {
                    (Some(number), _) => format!("#{number}"),
                    (None, Some(branch)) => branch.clone(),
                    (None, None) => format!("pipeline {}", pipeline.number),
                };
                DetectedEvent {
                    kind: event.on,
                    key: format!("ci:{}", pipeline.number),
                    context: format!(
                        "CI failed on {subject} (pipeline {}, {}): {}",
                        pipeline.number, pipeline.trigger, pipeline.url
                    ),
                    subject,
                }
            })
            .collect(),
        RoutineEventKind::TagCreated => snapshot
            .new_tags
            .iter()
            .map(|tag| DetectedEvent {
                kind: event.on,
                subject: tag.clone(),
                key: format!("tag:{tag}"),
                context: format!(
                    "Tag {tag} was created in {}/{}.",
                    repository.owner, repository.name
                ),
            })
            .collect(),
        // The hosts' APIs the Repo panel uses don't list notifications yet.
        RoutineEventKind::Mention => Vec::new(),
    }
}

fn repository_matches(filter: Option<&str>, repository: &RemoteRepository) -> bool {
    let Some(filter) = filter.map(str::trim).filter(|filter| !filter.is_empty()) else {
        return true;
    };
    let full_name = format!("{}/{}", repository.owner, repository.name);
    filter.eq_ignore_ascii_case(&full_name) || filter.eq_ignore_ascii_case(&repository.name)
}

fn pull_request_context(pull_request: &PullRequest) -> String {
    format!(
        "Pull request #{} “{}” by {} ({} → {}): {}",
        pull_request.number,
        pull_request.title,
        pull_request.author.display_name,
        pull_request.source_branch,
        pull_request.destination_branch,
        pull_request.url
    )
}

/// Tag names in `git ls-remote --tags` output, without the peeled `^{}` lines.
pub fn parse_remote_tags(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(|reference| reference.strip_prefix("refs/tags/"))
        .filter(|tag| !tag.ends_with("^{}"))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use repo_hosting::api::{Hosting, Participant, ParticipantRole, Person, PullRequestState};

    fn person(id: &str) -> Person {
        Person {
            id: id.to_string(),
            display_name: id.to_string(),
            nickname: Some(id.to_string()),
        }
    }

    fn repository() -> RemoteRepository {
        RemoteRepository {
            hosting: Hosting::GitHub,
            owner: "acme".to_string(),
            name: "app".to_string(),
            instance: None,
        }
    }

    fn time(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minutes * 60, 0).expect("valid time")
    }

    fn pull_request(number: u64, updated_minutes: i64, reviewer: Option<&str>) -> PullRequest {
        PullRequest {
            number,
            title: format!("PR {number}"),
            state: PullRequestState::Open,
            draft: false,
            author: person("bia"),
            source_branch: "feature".to_string(),
            source_repository: None,
            destination_branch: "main".to_string(),
            description: String::new(),
            comment_count: 0,
            open_task_count: 0,
            updated_at: Some(time(updated_minutes)),
            url: format!("https://github.com/acme/app/pull/{number}"),
            participants: reviewer
                .map(|reviewer| Participant {
                    person: person(reviewer),
                    role: ParticipantRole::Reviewer,
                    approved: false,
                    requested_changes: false,
                    participated_at: None,
                })
                .into_iter()
                .collect(),
        }
    }

    fn event(on: RoutineEventKind, debounce: Option<&str>) -> RoutineEvent {
        RoutineEvent {
            on,
            repo: None,
            base: Some("main".to_string()),
            debounce: debounce.map(str::to_string),
            prompt: String::new(),
        }
    }

    #[test]
    fn test_review_requested_waits_for_the_last_push() {
        let snapshot = RepositorySnapshot {
            pull_requests: vec![
                pull_request(12, 0, Some("me")),
                pull_request(13, 0, Some("ana")),
            ],
            ..Default::default()
        };
        let review = event(RoutineEventKind::PrReviewRequested, Some("10m"));
        assert!(detect(&review, &repository(), &snapshot, "me", time(-60), time(5)).is_empty());
        let events = detect(&review, &repository(), &snapshot, "me", time(-60), time(10));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].key, "review:12");
        assert_eq!(events[0].subject, "#12");
    }

    #[test]
    fn test_updated_pull_requests_since_watching_on_the_base() {
        let mut other_base = pull_request(14, 5, None);
        other_base.destination_branch = "release".to_string();
        let mut draft = pull_request(15, 5, None);
        draft.draft = true;
        let snapshot = RepositorySnapshot {
            pull_requests: vec![
                pull_request(12, -10, None),
                pull_request(13, 5, None),
                other_base,
                draft,
            ],
            ..Default::default()
        };
        let updated = event(RoutineEventKind::PrUpdated, None);
        let events = detect(&updated, &repository(), &snapshot, "me", time(0), time(6));
        let keys: Vec<&str> = events.iter().map(|event| event.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![format!("pr:13@{}", time(5).timestamp()).as_str()]
        );
    }

    #[test]
    fn test_failed_pipelines_and_new_tags() {
        let pipeline = |number: u64, state: PipelineState, minutes: i64| Pipeline {
            number,
            state,
            ref_name: Some("main".to_string()),
            pull_request: None,
            trigger: "push".to_string(),
            creator: None,
            commit: None,
            created_at: Some(time(minutes)),
            duration_seconds: None,
            url: format!("https://ci/{number}"),
        };
        let snapshot = RepositorySnapshot {
            pipelines: vec![
                pipeline(1, PipelineState::Failed, -5),
                pipeline(2, PipelineState::Failed, 3),
                pipeline(3, PipelineState::Passed, 4),
            ],
            new_tags: vec!["v2.1.0".to_string()],
            ..Default::default()
        };
        let failed = detect(
            &event(RoutineEventKind::CiFailed, None),
            &repository(),
            &snapshot,
            "me",
            time(0),
            time(6),
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].key, "ci:2");
        let tags = detect(
            &event(RoutineEventKind::TagCreated, None),
            &repository(),
            &snapshot,
            "me",
            time(0),
            time(6),
        );
        assert_eq!(tags[0].key, "tag:v2.1.0");
    }

    #[test]
    fn test_repository_filter() {
        assert!(repository_matches(None, &repository()));
        assert!(repository_matches(Some("acme/app"), &repository()));
        assert!(repository_matches(Some("APP"), &repository()));
        assert!(!repository_matches(Some("acme/site"), &repository()));
    }

    #[test]
    fn test_parse_remote_tags() {
        let output = "abc\trefs/tags/v1.0.0\nabd\trefs/tags/v1.0.0^{}\nabe\trefs/tags/v1.1.0\n";
        assert_eq!(parse_remote_tags(output), vec!["v1.0.0", "v1.1.0"]);
    }
}
