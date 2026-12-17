use acp_thread::{SUBAGENT_SESSION_INFO_META_KEY, SubagentSessionInfo};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, SharedString, Task, WeakEntity};
use i18n::t;
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::sync::Arc;
use task_agents::{ActiveTaskAgents, DEFAULT_ASK_TURNS, TaskAgent, command_slug};

use crate::{
    AgentTool, CopyPathTool, CreateDirectoryTool, CreateThreadTool, DeletePathTool, EditFileTool,
    MovePathTool, SpawnAgentTool, TerminalTool, Thread, ThreadEnvironment, ToolCallEventStream,
    ToolInput, WriteFileTool,
};

/// Ask another task agent of the project a question and get its answer.
///
/// - Use it when another agent knows something you need: ask /testes about coverage, /ci about
///   a failing job.
/// - The other agent doesn't see your conversation. Put everything it needs in the question:
///   files, branch, pull request, what you already found.
/// - It answers read-only and in a few turns; it can't change files or ask anyone else.
/// - Only agents that accept your questions can be asked. An error lists the ones you can ask.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct AskAgentToolInput {
    /// The command of the agent to ask, with or without the slash (e.g. `testes`).
    pub agent: String,
    /// The question, with all the context the other agent needs.
    pub question: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AskAgentToolOutput {
    Answer {
        agent: String,
        answer: String,
        session_info: SubagentSessionInfo,
    },
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_info: Option<SubagentSessionInfo>,
    },
}

impl From<AskAgentToolOutput> for LanguageModelToolResultContent {
    fn from(output: AskAgentToolOutput) -> Self {
        let value = match output {
            AskAgentToolOutput::Answer { agent, answer, .. } => {
                serde_json::json!({ "agent": agent, "answer": answer })
            }
            AskAgentToolOutput::Error { error, .. } => serde_json::json!({ "error": error }),
        };
        serde_json::to_string(&value)
            .unwrap_or_else(|error| format!("Failed to serialize ask_agent output: {error}"))
            .into()
    }
}

/// Tools the asked agent goes without: it answers, it doesn't act, and it doesn't pass the
/// question on.
const ANSWER_WITHOUT: &[&str] = &[
    EditFileTool::NAME,
    WriteFileTool::NAME,
    DeletePathTool::NAME,
    MovePathTool::NAME,
    CopyPathTool::NAME,
    CreateDirectoryTool::NAME,
    TerminalTool::NAME,
    SpawnAgentTool::NAME,
    CreateThreadTool::NAME,
    AskAgentTool::NAME,
];

/// The asked agent as it answers: read-only, and unable to ask on.
pub fn answering_agent(mut agent: TaskAgent) -> TaskAgent {
    for tool in ANSWER_WITHOUT {
        agent.tools.insert(tool.to_string(), false);
    }
    agent
}

/// The agent `asker` may put a question to by `command`, or why it may not.
pub fn resolve_askable(
    command: &str,
    asker: Option<&str>,
    askable: &[TaskAgent],
) -> Result<TaskAgent, String> {
    let wanted = command_slug(command.trim().trim_start_matches('/'));
    if let Some(agent) = askable.iter().find(|agent| agent.command == wanted) {
        return Ok(agent.clone());
    }
    let available = askable
        .iter()
        .map(|agent| format!("/{}", agent.command))
        .collect::<Vec<_>>();
    let asker = asker.map_or("you".to_string(), |asker| format!("/{asker}"));
    Err(if available.is_empty() {
        format!(
            "No agent accepts questions from {asker}. An agent takes them when its \"Outro agente\" trigger lists the asker."
        )
    } else {
        format!(
            "/{wanted} doesn't accept questions from {asker}. Agents you can ask: {}.",
            available.join(", ")
        )
    })
}

pub struct AskAgentTool {
    environment: Rc<dyn ThreadEnvironment>,
    thread: WeakEntity<Thread>,
}

impl AskAgentTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>, thread: WeakEntity<Thread>) -> Self {
        Self {
            environment,
            thread,
        }
    }
}

impl AgentTool for AskAgentTool {
    type Input = AskAgentToolInput;
    type Output = AskAgentToolOutput;

    const NAME: &'static str = "ask_agent";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        let agent = match input {
            Ok(input) => Some(input.agent),
            Err(value) => value
                .get("agent")
                .and_then(|agent| agent.as_str())
                .map(str::to_string),
        };
        match agent {
            Some(agent) => t!(
                "agent.ask_agent.title",
                agent = agent.trim().trim_start_matches('/')
            ),
            None => t!("agent.ask_agent.title_pending"),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| AskAgentToolOutput::Error {
                    error: error.to_string(),
                    session_info: None,
                })?;

            let (subagent, target, asker, mut session_info) =
                cx.update(|cx| {
                    let asking_agent = self
                        .thread
                        .upgrade()
                        .and_then(|thread| thread.read(cx).task_agent().cloned());
                    let asker = asking_agent.as_ref().map(|agent| agent.command.clone());
                    let max_turns = asking_agent
                        .as_ref()
                        .map_or(DEFAULT_ASK_TURNS, |agent| agent.limits.ask_turns())
                        as usize;
                    let askable = ActiveTaskAgents::askable_by(asker.as_deref(), cx);
                    let target = resolve_askable(&input.agent, asker.as_deref(), &askable)
                        .map_err(|error| AskAgentToolOutput::Error {
                            error,
                            session_info: None,
                        })?;
                    let label = t!("agent.ask_agent.title", agent = target.command).to_string();
                    let subagent = self
                        .environment
                        .ask_task_agent(label, answering_agent(target.clone()), max_turns, cx)
                        .map_err(|error| AskAgentToolOutput::Error {
                            error: error.to_string(),
                            session_info: None,
                        })?;
                    let session_info = SubagentSessionInfo {
                        session_id: subagent.id(),
                        message_start_index: subagent.num_entries(cx),
                        message_end_index: None,
                    };
                    event_stream.update_fields(|update| {
                        update.meta(acp_v2::Meta::from_iter([(
                            SUBAGENT_SESSION_INFO_META_KEY.into(),
                            serde_json::json!(&session_info),
                        )]))
                    });
                    Ok((subagent, target, asker, session_info))
                })?;

            let from = asker.map_or("The user".to_string(), |asker| {
                format!("The /{asker} agent")
            });
            let message = format!(
                "{from} asks you a question. Answer it directly and briefly; you are read-only \
                 here and can't change files or ask other agents.\n\n{}",
                input.question.trim()
            );
            let send_result = subagent.send(message, cx).await;
            session_info.message_end_index =
                cx.update(|cx| Some(subagent.num_entries(cx).saturating_sub(1)));
            let meta = acp_v2::Meta::from_iter([(
                SUBAGENT_SESSION_INFO_META_KEY.into(),
                serde_json::json!(&session_info),
            )]);
            let (shown, result) = match send_result {
                Ok(answer) => (
                    answer.clone(),
                    Ok(AskAgentToolOutput::Answer {
                        agent: target.command,
                        answer,
                        session_info,
                    }),
                ),
                Err(error) => {
                    let error = format!("{error:#}");
                    (
                        error.clone(),
                        Err(AskAgentToolOutput::Error {
                            error,
                            session_info: Some(session_info),
                        }),
                    )
                }
            };
            event_stream.update_fields(|update| update.content(vec![shown.into()]).meta(meta));
            result
        })
    }

    fn replay(
        &self,
        _input: Self::Input,
        output: Self::Output,
        event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        let (content, session_info) = match output {
            AskAgentToolOutput::Answer {
                answer,
                session_info,
                ..
            } => (answer, Some(session_info)),
            AskAgentToolOutput::Error {
                error,
                session_info,
            } => (error, session_info),
        };
        event_stream.update_fields(|update| {
            let update = update.content(vec![content.into()]);
            match session_info {
                Some(session_info) => update.meta(acp_v2::Meta::from_iter([(
                    SUBAGENT_SESSION_INFO_META_KEY.into(),
                    serde_json::json!(&session_info),
                )])),
                None => update,
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use task_agents::{TaskAgentSource, parse_task_agent};

    fn agent(name: &str, accepts: &str) -> TaskAgent {
        parse_task_agent(
            Path::new(&format!("/app/.asylum/agents/{name}.md")),
            &format!("---\nname: {name}\ntriggers:\n  agents: [{accepts}]\n---\nResponde."),
            TaskAgentSource::Project {
                worktree_root_name: "app".into(),
            },
        )
        .expect("agent should parse")
    }

    #[test]
    fn test_only_agents_that_accept_the_asker_answer() {
        let testes = agent("testes", "revisar");
        let ci = agent("ci", "triagem");
        assert!(testes.accepts_questions_from(Some("revisar")));
        assert!(!testes.accepts_questions_from(Some("triagem")));
        // You, from a thread without a task agent, may ask anyone who takes questions.
        assert!(ci.accepts_questions_from(None));

        let askable = vec![testes];
        assert_eq!(
            resolve_askable("/testes", Some("revisar"), &askable).map(|agent| agent.command),
            Ok("testes".to_string())
        );
        let error = resolve_askable("ci", Some("revisar"), &askable).unwrap_err();
        assert!(error.contains("/testes"), "{error}");
    }

    #[test]
    fn test_answering_agent_is_read_only_and_cannot_ask_on() {
        let answering = answering_agent(agent("testes", "revisar"));
        for tool in [EditFileTool::NAME, TerminalTool::NAME, AskAgentTool::NAME] {
            assert_eq!(answering.tools.get(tool), Some(&false), "{tool}");
        }
    }
}
