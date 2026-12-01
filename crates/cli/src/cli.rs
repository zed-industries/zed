use std::path::PathBuf;

use anyhow::Result;
use collections::HashMap;
pub use ipc_channel::ipc;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct IpcHandshake {
    pub requests: ipc::IpcSender<CliRequest>,
    pub responses: ipc::IpcReceiver<CliResponse>,
}

/// Controls how CLI paths are opened — whether to reuse existing windows,
/// create new ones, or add to the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OpenBehavior {
    /// Consult the user's `cli_default_open_behavior` setting.
    #[default]
    Default,
    /// Always create a new window. No matching against existing worktrees.
    /// Corresponds to `zed -n`.
    AlwaysNew,
    /// Create a new window unless opening a subpath of an existing project.
    PreferNewWindow,
    /// Match broadly including subdirectories, and fall back to any existing
    /// window if no worktree matched. Corresponds to `zed -a`.
    Add,
    /// Open directories as a new workspace in the current Zed window's sidebar.
    /// Reuse existing windows for files in open worktrees.
    /// Corresponds to `zed -e`.
    ExistingWindow,
    /// New window for directories, reuse existing window for files in open
    /// worktrees. The classic pre-sidebar behavior.
    /// Corresponds to `zed --classic`.
    Classic,
    /// Replace the content of an existing window with a new workspace.
    /// Corresponds to `zed -r`.
    Reuse,
}

/// The setting-level enum for configuring default behavior. This only has
/// two values because the other modes are always explicitly requested via
/// CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliBehaviorSetting {
    /// Open directories as a new workspace in the current Zed window's sidebar.
    ExistingWindow,
    /// Open paths in a new window unless they are subpaths of an existing project.
    NewWindow,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum CliRequest {
    Open {
        paths: Vec<String>,
        urls: Vec<String>,
        diff_paths: Vec<[String; 2]>,
        diff_all: bool,
        wsl: Option<String>,
        wait: bool,
        #[serde(default)]
        open_behavior: OpenBehavior,
        env: Option<HashMap<String, String>>,
        user_data_dir: Option<String>,
        dev_container: bool,
        #[serde(default)]
        cwd: Option<PathBuf>,
    },
    SetOpenBehavior {
        behavior: CliBehaviorSetting,
    },
    /// Print a diagnostic snapshot of the app's GPUI and platform state.
    DebugState,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum CliResponse {
    Ping,
    Stdout { message: String },
    Stderr { message: String },
    Exit { status: i32 },
    PromptOpenBehavior,
}

/// When Zed started not as an *.app but as a binary (e.g. local development),
/// there's a possibility to tell it to behave "regularly".
///
/// Note that in the main zed binary, this variable is unset after it's read for the first time,
/// therefore it should always be accessed through the `FORCE_CLI_MODE` static.
pub const FORCE_CLI_MODE_ENV_VAR_NAME: &str = "ZED_FORCE_CLI_MODE";

/// Abstracts the transport for sending CLI responses (Zed → CLI).
///
/// Production code uses `IpcSender<CliResponse>`. Tests can provide in-memory
/// implementations to avoid OS-level IPC.
pub trait CliResponseSink: Send + 'static {
    fn send(&self, response: CliResponse) -> Result<()>;
}

impl CliResponseSink for ipc::IpcSender<CliResponse> {
    fn send(&self, response: CliResponse) -> Result<()> {
        ipc::IpcSender::send(self, response).map_err(|error| anyhow::anyhow!("{error}"))
    }
}

/// Abstracts the transport for sending CLI requests (CLI → Zed).
///
/// Dropping the sink must close the request channel.
pub trait CliRequestSink {
    fn send(&self, request: CliRequest) -> Result<()>;
}

impl CliRequestSink for ipc::IpcSender<CliRequest> {
    fn send(&self, request: CliRequest) -> Result<()> {
        ipc::IpcSender::send(self, request).map_err(|error| anyhow::anyhow!("{error}"))
    }
}

/// Handles Zed's responses on the CLI side until Zed sends `Exit`.
///
/// Returns the exit status, or `None` if the response channel closed first.
/// When Zed asks how to open paths and `prompt` makes no choice, the request
/// channel is closed instead of sending a default, so Zed opens with its
/// default behavior without saving it to the settings.
pub fn run_cli_response_loop(
    requests: impl CliRequestSink,
    mut next_response: impl FnMut() -> Option<CliResponse>,
    mut on_stdout: impl FnMut(String),
    mut on_stderr: impl FnMut(String),
    mut prompt: impl FnMut() -> Option<CliBehaviorSetting>,
) -> Result<Option<i32>> {
    let mut requests = Some(requests);
    while let Some(response) = next_response() {
        match response {
            CliResponse::Ping => {}
            CliResponse::Stdout { message } => on_stdout(message),
            CliResponse::Stderr { message } => on_stderr(message),
            CliResponse::Exit { status } => return Ok(Some(status)),
            CliResponse::PromptOpenBehavior => {
                if let Some(behavior) = prompt()
                    && let Some(requests) = &requests
                {
                    requests.send(CliRequest::SetOpenBehavior { behavior })?;
                } else {
                    requests = None;
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[derive(Default)]
    struct Recorded {
        requests: Vec<CliRequest>,
        closed: bool,
    }

    struct RecordingSink(Rc<RefCell<Recorded>>);

    impl CliRequestSink for RecordingSink {
        fn send(&self, request: CliRequest) -> Result<()> {
            self.0.borrow_mut().requests.push(request);
            Ok(())
        }
    }

    impl Drop for RecordingSink {
        fn drop(&mut self) {
            self.0.borrow_mut().closed = true;
        }
    }

    /// Returns the exit status, the recorded requests and whether the request
    /// channel was already closed when Zed sent `Exit`.
    fn run(prompt_choice: Option<CliBehaviorSetting>) -> (Option<i32>, Vec<CliRequest>, bool) {
        let recorded = Rc::new(RefCell::new(Recorded::default()));
        let mut closed_before_exit = false;
        let mut responses = vec![
            CliResponse::PromptOpenBehavior,
            CliResponse::Exit { status: 0 },
        ]
        .into_iter();
        let status = run_cli_response_loop(
            RecordingSink(recorded.clone()),
            || {
                let response = responses.next();
                if matches!(response, Some(CliResponse::Exit { .. })) {
                    closed_before_exit = recorded.borrow().closed;
                }
                response
            },
            |_| {},
            |_| {},
            || prompt_choice,
        )
        .unwrap();
        let requests = std::mem::take(&mut recorded.borrow_mut().requests);
        (status, requests, closed_before_exit)
    }

    #[test]
    fn test_declined_prompt_closes_channel_without_saving() {
        let (status, requests, closed_before_exit) = run(None);
        assert_eq!(status, Some(0));
        assert!(requests.is_empty());
        assert!(closed_before_exit);
    }

    #[test]
    fn test_chosen_prompt_sends_behavior() {
        let (status, requests, closed_before_exit) = run(Some(CliBehaviorSetting::NewWindow));
        assert_eq!(status, Some(0));
        assert!(matches!(
            requests.as_slice(),
            [CliRequest::SetOpenBehavior {
                behavior: CliBehaviorSetting::NewWindow
            }]
        ));
        assert!(!closed_before_exit);
    }
}
