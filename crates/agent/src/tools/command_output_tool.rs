use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use std::rc::Rc;
use std::sync::Arc;

use super::terminal_tool::{TerminalOutputSelection, select_terminal_output_lines};
use crate::{AgentTool, ThreadEnvironment, ToolCallEventStream, ToolInput};

/// Returns what a command that you started with the terminal tool and `run_in_background` has printed so far, while it is still running.
///
/// Use this to check on the progress of a long command, or to look for an early error, without stopping it. The command keeps running, and its full result is still delivered as a new message when it finishes, so do not call this repeatedly just to wait for the end.
///
/// Without `head_lines` and `tail_lines`, this returns the end of the output, as much as the terminal tool would return (16 KB by default), starting at a whole line. With `head_lines` and/or `tail_lines`, it returns those lines of the whole output instead; when both are specified, the first `head_lines` lines are returned, then a blank line, then the last `tail_lines` lines.
///
/// Only commands that you started in the background, and that have not finished, can be read.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct CommandOutputToolInput {
    /// The terminal_id that the terminal tool returned when it started the command in the background.
    pub terminal_id: String,
    /// Return only the first N lines of the output so far. Avoid requesting too many lines, or the response may waste tokens or exceed the context window.
    #[serde(default)]
    pub head_lines: Option<usize>,
    /// Return only the last N lines of the output so far. Avoid requesting too many lines, or the response may waste tokens or exceed the context window.
    #[serde(default)]
    pub tail_lines: Option<usize>,
}

pub struct CommandOutputTool {
    environment: Rc<dyn ThreadEnvironment>,
}

impl CommandOutputTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self { environment }
    }
}

impl AgentTool for CommandOutputTool {
    type Input = CommandOutputToolInput;
    type Output = String;

    const NAME: &'static str = "command_output";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Read
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "Read background command output".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|error| error.to_string())?;
            let terminal_id = acp_v2::TerminalId::new(input.terminal_id);
            let terminal = cx
                .update(|cx| {
                    self.environment
                        .background_command_terminal(&terminal_id, cx)
                })
                .map_err(|error| format!("{error:#}"))?;
            let selection = TerminalOutputSelection {
                head_lines: input.head_lines,
                tail_lines: input.tail_lines,
            };
            let output_limit = cx.update(|cx| {
                agent_settings::AgentSettings::get_global(cx).terminal_output_limit_bytes
            });
            let max_bytes = (!selection.is_enabled()).then_some(output_limit as usize);
            let output = terminal
                .current_output_tail(max_bytes, cx)
                .map_err(|error| format!("{error:#}"))?;
            Ok(describe_output(
                output.output.trim(),
                output.truncated,
                output.exit_status.is_some(),
                selection,
            ))
        })
    }
}

fn describe_output(
    output: &str,
    truncated: bool,
    finished: bool,
    selection: TerminalOutputSelection,
) -> String {
    let (state, so_far, nothing) = if finished {
        (
            "The command has just finished. Its result will be delivered to you as a new message.",
            "",
            "It did not print anything.",
        )
    } else {
        (
            "The command is still running. Its result will be delivered to you as a new message \
             when it finishes.",
            " so far",
            "It has not printed anything yet.",
        )
    };
    let content = select_terminal_output_lines(output, selection);
    if content.is_empty() {
        return format!("{state}\n\n{nothing}");
    }
    let heading = if truncated {
        format!(
            "Its output is too long. The last {} bytes{so_far}:",
            content.len()
        )
    } else {
        format!("Its output{so_far}:")
    };
    format!("{state}\n\n{heading}\n\n```\n{content}\n```")
}
