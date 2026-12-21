use super::*;
use acp_thread::{
    AgentConnection, AgentModelGroupName, AgentModelId, AgentModelList, AgentThreadEntry,
    ClientUserMessageId, PermissionOptions, ProcessOutput, ThreadStatus,
};
use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::{AgentProfileId, AgentSettings, AutoCompactThreshold, COMPACTION_PROMPT};
use anyhow::Result;
use client::{Client, RefreshLlmTokenListener, UserStore};
use collections::IndexMap;
use context_server::{ContextServer, ContextServerCommand, ContextServerId};
use feature_flags::FeatureFlagAppExt as _;
use fs::{FakeFs, Fs};
use futures::{
    FutureExt as _, StreamExt,
    channel::{
        mpsc::{self, UnboundedReceiver},
        oneshot,
    },
    future::{Fuse, Shared},
};
use gpui::{
    App, AppContext, AsyncApp, Entity, Task, TestAppContext, UpdateGlobal,
    http_client::FakeHttpClient,
};
use indoc::indoc;
use language_model::{
    CompletionIntent, LanguageModelCompletionError, LanguageModelCompletionEvent, LanguageModelId,
    LanguageModelImageExt, LanguageModelName, LanguageModelProviderId, LanguageModelProviderName,
    LanguageModelRegistry, LanguageModelRequest, LanguageModelRequestMessage,
    LanguageModelToolResult, LanguageModelToolUse, MessageContent, ProviderErrorCategory, Role,
    StopReason, TokenUsage, fake_provider::FakeLanguageModelProvider,
};
use pretty_assertions::assert_eq;
use project::{
    Project, context_server_store::ContextServerStore, project_settings::ProjectSettings,
};
use prompt_store::ProjectContext;
use reqwest_client::ReqwestClient;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use settings::{LanguageModelProviderSetting, LanguageModelSelection, Settings, SettingsStore};
use std::{
    path::Path,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use util::path;

pub(crate) mod test_tools;
use test_tools::*;

/// Returns the fake provider that serves the registry's default model.
pub(crate) fn init_test(cx: &mut TestAppContext) -> Arc<FakeLanguageModelProvider> {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        LanguageModelRegistry::test(cx)
    })
}

pub(crate) fn release_dropped_entities(cx: &mut TestAppContext) {
    cx.update(|_| ());
    cx.run_until_parked();
}

pub(crate) struct FakeTerminalHandle {
    killed: Arc<AtomicBool>,
    stopped_by_user: Arc<AtomicBool>,
    exit_sender: std::cell::RefCell<Option<futures::channel::oneshot::Sender<()>>>,
    wait_for_exit: Shared<Task<acp_v2::TerminalExitStatus>>,
    output: ProcessOutput,
    id: acp_v2::TerminalId,
}

impl FakeTerminalHandle {
    pub(crate) fn new_never_exits(cx: &mut App) -> Self {
        let killed = Arc::new(AtomicBool::new(false));
        let stopped_by_user = Arc::new(AtomicBool::new(false));

        let (exit_sender, exit_receiver) = futures::channel::oneshot::channel();

        let wait_for_exit = cx
            .spawn(async move |_cx| {
                // Wait for the exit signal (sent when kill() is called)
                let _ = exit_receiver.await;
                acp_v2::TerminalExitStatus::new()
            })
            .shared();

        Self {
            killed,
            stopped_by_user,
            exit_sender: std::cell::RefCell::new(Some(exit_sender)),
            wait_for_exit,
            output: ProcessOutput::new("partial output".to_string(), false),
            id: acp_v2::TerminalId::new("fake_terminal".to_string()),
        }
    }

    pub(crate) fn new_with_immediate_exit(cx: &mut App, exit_code: i64) -> Self {
        let killed = Arc::new(AtomicBool::new(false));
        let stopped_by_user = Arc::new(AtomicBool::new(false));
        let (exit_sender, _exit_receiver) = futures::channel::oneshot::channel();

        let wait_for_exit = cx
            .spawn(async move |_cx| acp_v2::TerminalExitStatus::new().exit_code(exit_code))
            .shared();

        Self {
            killed,
            stopped_by_user,
            exit_sender: std::cell::RefCell::new(Some(exit_sender)),
            wait_for_exit,
            output: ProcessOutput::new("command output".to_string(), false),
            id: acp_v2::TerminalId::new("fake_terminal".to_string()),
        }
    }

    pub(crate) fn with_output(mut self, output: ProcessOutput) -> Self {
        self.output = output;
        self
    }

    pub(crate) fn was_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    pub(crate) fn set_stopped_by_user(&self, stopped: bool) {
        self.stopped_by_user.store(stopped, Ordering::SeqCst);
    }

    pub(crate) fn signal_exit(&self) {
        if let Some(sender) = self.exit_sender.borrow_mut().take() {
            let _ = sender.send(());
        }
    }
}

impl crate::TerminalHandle for FakeTerminalHandle {
    fn id(&self, _cx: &AsyncApp) -> Result<acp_v2::TerminalId> {
        Ok(self.id.clone())
    }

    fn current_output(&self, _cx: &AsyncApp) -> Result<ProcessOutput> {
        Ok(self.output.clone())
    }

    fn current_output_tail(
        &self,
        max_bytes: Option<usize>,
        _cx: &AsyncApp,
    ) -> Result<ProcessOutput> {
        let Some(max_bytes) = max_bytes else {
            return Ok(self.output.clone());
        };
        let tail = acp_thread::tail_at_line_boundary(&self.output.output, max_bytes);
        Ok(ProcessOutput {
            output: tail.to_string(),
            truncated: tail.len() < self.output.output.len(),
            exit_status: self.output.exit_status.clone(),
        })
    }

    fn wait_for_exit(&self, _cx: &AsyncApp) -> Result<Shared<Task<acp_v2::TerminalExitStatus>>> {
        Ok(self.wait_for_exit.clone())
    }

    fn kill(&self, _cx: &AsyncApp) -> Result<()> {
        self.killed.store(true, Ordering::SeqCst);
        self.signal_exit();
        Ok(())
    }

    fn was_stopped_by_user(&self, _cx: &AsyncApp) -> Result<bool> {
        Ok(self.stopped_by_user.load(Ordering::SeqCst))
    }
}

struct FakeSubagentHandle {
    session_id: acp_v2::SessionId,
    send_task: Shared<Task<String>>,
}

impl SubagentHandle for FakeSubagentHandle {
    fn id(&self) -> acp_v2::SessionId {
        self.session_id.clone()
    }

    fn num_entries(&self, _cx: &App) -> usize {
        0
    }

    fn send(&self, _message: String, cx: &AsyncApp) -> Task<Result<String>> {
        let task = self.send_task.clone();
        cx.background_spawn(async move { Ok(task.await) })
    }
}

#[derive(Default)]
pub(crate) struct FakeThreadEnvironment {
    terminal_handle: Option<Rc<FakeTerminalHandle>>,
    subagent_handle: Option<Rc<FakeSubagentHandle>>,
    terminal_creations: Arc<AtomicUsize>,
    terminal_output_limits: std::cell::RefCell<Vec<Option<u64>>>,
    subagent_models: std::cell::RefCell<Vec<Option<AgentModelId>>>,
    background_messages: std::cell::RefCell<Vec<String>>,
    background_commands: std::cell::RefCell<Vec<String>>,
    background_commands_stopped_by_agent: std::cell::Cell<bool>,
}

impl FakeThreadEnvironment {
    /// The commands the terminal tool reported as left running.
    pub(crate) fn background_commands(&self) -> Vec<String> {
        self.background_commands.borrow().clone()
    }

    /// Makes the environment answer that the agent stopped the commands that
    /// finish from now on.
    pub(crate) fn set_background_commands_stopped_by_agent(&self, stopped: bool) {
        self.background_commands_stopped_by_agent.set(stopped);
    }

    pub(crate) fn terminal(&self) -> Rc<FakeTerminalHandle> {
        self.terminal_handle
            .clone()
            .expect("Terminal handle not available on FakeThreadEnvironment")
    }

    pub(crate) fn background_messages(&self) -> Vec<String> {
        self.background_messages.borrow().clone()
    }

    pub(crate) fn with_terminal(self, terminal_handle: FakeTerminalHandle) -> Self {
        Self {
            terminal_handle: Some(terminal_handle.into()),
            ..self
        }
    }

    fn with_subagent(self, subagent_handle: FakeSubagentHandle) -> Self {
        Self {
            subagent_handle: Some(subagent_handle.into()),
            ..self
        }
    }

    pub(crate) fn terminal_creation_count(&self) -> usize {
        self.terminal_creations.load(Ordering::SeqCst)
    }

    pub(crate) fn terminal_output_limits(&self) -> Vec<Option<u64>> {
        self.terminal_output_limits.borrow().clone()
    }

    fn subagent_models(&self) -> Vec<Option<AgentModelId>> {
        self.subagent_models.borrow().clone()
    }
}

impl crate::ThreadEnvironment for FakeThreadEnvironment {
    fn create_terminal(
        &self,
        _command: String,
        _extra_env: Vec<(String, String)>,
        _cwd: Option<std::path::PathBuf>,
        output_byte_limit: Option<u64>,
        _sandbox_wrap: Option<acp_thread::SandboxWrap>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<Rc<dyn crate::TerminalHandle>>> {
        self.terminal_creations.fetch_add(1, Ordering::SeqCst);
        self.terminal_output_limits
            .borrow_mut()
            .push(output_byte_limit);
        let handle = self
            .terminal_handle
            .clone()
            .expect("Terminal handle not available on FakeThreadEnvironment");
        Task::ready(Ok(handle as Rc<dyn crate::TerminalHandle>))
    }

    fn create_subagent(
        &self,
        _label: String,
        model: Option<AgentModelId>,
        _cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        self.subagent_models.borrow_mut().push(model);
        Ok(self
            .subagent_handle
            .clone()
            .expect("Subagent handle not available on FakeThreadEnvironment")
            as Rc<dyn SubagentHandle>)
    }

    fn deliver_background_message(&self, message: String, _cx: &mut App) -> Result<()> {
        self.background_messages.borrow_mut().push(message);
        Ok(())
    }

    fn register_background_command(
        &self,
        _id: acp_v2::TerminalId,
        command: String,
        _terminal: Rc<dyn crate::TerminalHandle>,
        _cx: &mut App,
    ) {
        self.background_commands.borrow_mut().push(command);
    }

    fn background_command_finished(&self, _id: &acp_v2::TerminalId, _cx: &mut App) -> bool {
        self.background_commands_stopped_by_agent.get()
    }
}

/// Environment that creates multiple independent terminal handles for testing concurrent terminals.
struct MultiTerminalEnvironment {
    handles: std::cell::RefCell<Vec<Rc<FakeTerminalHandle>>>,
}

impl MultiTerminalEnvironment {
    fn new() -> Self {
        Self {
            handles: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn handles(&self) -> Vec<Rc<FakeTerminalHandle>> {
        self.handles.borrow().clone()
    }
}

impl crate::ThreadEnvironment for MultiTerminalEnvironment {
    fn create_terminal(
        &self,
        _command: String,
        _extra_env: Vec<(String, String)>,
        _cwd: Option<std::path::PathBuf>,
        _output_byte_limit: Option<u64>,
        _sandbox_wrap: Option<acp_thread::SandboxWrap>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Rc<dyn crate::TerminalHandle>>> {
        let handle = Rc::new(cx.update(|cx| FakeTerminalHandle::new_never_exits(cx)));
        self.handles.borrow_mut().push(handle.clone());
        Task::ready(Ok(handle as Rc<dyn crate::TerminalHandle>))
    }

    fn create_subagent(
        &self,
        _label: String,
        _model: Option<AgentModelId>,
        _cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        unimplemented!()
    }
}

fn always_allow_tools(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
        agent_settings::AgentSettings::override_global(settings, cx);
    });
}

/// Turns terminal sandboxing off so the non-sandboxed `TerminalTool` is the
/// variant exposed to the model as `terminal`. Tests that register
/// `TerminalTool` directly need this because the sandboxing feature flag is
/// enabled for all, in which case `Thread::enabled_tools` would otherwise
/// expose `SandboxedTerminalTool` under that name instead.
fn disable_sandboxing(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.sandbox_permissions.allow_unsandboxed = true;
        agent_settings::AgentSettings::override_global(settings, cx);
    });
}

#[gpui::test]
async fn test_echo(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Testing: Reply with 'Hello'"],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hello");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    let events = events.collect().await;
    thread.update(cx, |thread, _cx| {
        assert_eq!(
            thread.last_received_or_pending_message().unwrap().role(),
            Role::Assistant
        );
        assert_eq!(
            thread
                .last_received_or_pending_message()
                .unwrap()
                .to_markdown(),
            "Hello\n"
        )
    });
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::EndTurn]);
}

#[gpui::test]
async fn test_terminal_tool_timeout_kills_handle(cx: &mut TestAppContext) {
    init_test(cx);
    always_allow_tools(cx);

    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;

    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));
    let handle = environment.terminal_handle.clone().unwrap();

    #[allow(clippy::arc_with_non_send_sync)]
    let tool = Arc::new(crate::TerminalTool::new(project, environment));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::TerminalToolInput {
                command: "sleep 1000".to_string(),
                cd: ".".to_string(),
                timeout_ms: Some(5),
                ..Default::default()
            }),
            event_stream,
            cx,
        )
    });

    let update = rx.expect_update_fields().await;
    assert!(
        update.content.value().iter().any(|blocks| {
            blocks
                .iter()
                .any(|c| matches!(c, acp_v2::ToolCallContent::Terminal(_)))
        }),
        "expected tool call update to include terminal content"
    );

    let mut task_future: Pin<Box<Fuse<Task<Result<String, String>>>>> = Box::pin(task.fuse());

    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    loop {
        if let Some(result) = task_future.as_mut().now_or_never() {
            let result = result.expect("terminal tool task should complete");

            assert!(
                handle.was_killed(),
                "expected terminal handle to be killed on timeout"
            );
            assert!(
                result.contains("partial output"),
                "expected result to include terminal output, got: {result}"
            );
            return;
        }

        if std::time::Instant::now() >= deadline {
            panic!("timed out waiting for terminal tool task to complete");
        }

        cx.run_until_parked();
        cx.background_executor.timer(Duration::from_millis(1)).await;
    }
}

#[gpui::test]
#[ignore]
async fn test_terminal_tool_without_timeout_does_not_kill_handle(cx: &mut TestAppContext) {
    init_test(cx);
    always_allow_tools(cx);

    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;

    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));
    let handle = environment.terminal_handle.clone().unwrap();

    #[allow(clippy::arc_with_non_send_sync)]
    let tool = Arc::new(crate::TerminalTool::new(project, environment));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let _task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::TerminalToolInput {
                command: "sleep 1000".to_string(),
                cd: ".".to_string(),
                timeout_ms: None,
                ..Default::default()
            }),
            event_stream,
            cx,
        )
    });

    let update = rx.expect_update_fields().await;
    assert!(
        update.content.value().iter().any(|blocks| {
            blocks
                .iter()
                .any(|c| matches!(c, acp_v2::ToolCallContent::Terminal(_)))
        }),
        "expected tool call update to include terminal content"
    );

    cx.background_executor
        .timer(Duration::from_millis(25))
        .await;

    assert!(
        !handle.was_killed(),
        "did not expect terminal handle to be killed without a timeout"
    );
}

#[gpui::test]
async fn test_thinking(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                [indoc! {"
                    Testing:

                    Generate a thinking step where you just think the word 'Think',
                    and have your final answer be 'Hello'
                "}],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Thinking {
            text: "Think".to_string(),
            signature: None,
        },
    );
    fake.send_last_text(&model, "Hello");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    let events = events.collect().await;
    thread.update(cx, |thread, _cx| {
        assert_eq!(
            thread.last_received_or_pending_message().unwrap().role(),
            Role::Assistant
        );
        assert_eq!(
            thread
                .last_received_or_pending_message()
                .unwrap()
                .to_markdown(),
            indoc! {"
                <think>Think</think>
                Hello
            "}
        )
    });
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::EndTurn]);
}

#[gpui::test]
async fn test_thinking_allowed_when_model_cannot_disable_thinking(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    fake.update_model("fake", |model| model.supports_thinking = true);

    // With thinking toggled off, a model that can disable thinking honors
    // the toggle...
    thread.update(cx, |thread, cx| {
        thread.refresh_model(&model.provider_id, cx);
        thread.set_thinking_enabled(false, cx);
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .unwrap();
        assert!(!request.thinking_allowed);
    });

    // ...but a model that always thinks ignores the stale toggle state.
    fake.update_model("fake", |model| model.supports_disabling_thinking = false);
    thread.update(cx, |thread, cx| {
        thread.refresh_model(&model.provider_id, cx);
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .unwrap();
        assert!(request.thinking_allowed);
    });

    // A model-level capability can be overridden by the selected effort.
    fake.update_model("fake", |model| {
        model.supported_effort_levels = [
            language_model::LanguageModelEffortLevel {
                name: "High".into(),
                value: "high".into(),
                is_default: true,
                supports_disabling_thinking: Some(true),
            },
            language_model::LanguageModelEffortLevel {
                name: "Max".into(),
                value: "max".into(),
                is_default: false,
                supports_disabling_thinking: None,
            },
        ]
        .into();
    });
    thread.update(cx, |thread, cx| {
        thread.refresh_model(&model.provider_id, cx);
        thread.set_thinking_effort(Some("high".to_string()), cx);
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .unwrap();
        assert!(!request.thinking_allowed);

        thread.set_thinking_effort(Some("max".to_string()), cx);
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .unwrap();
        assert!(request.thinking_allowed);
    });
}

#[gpui::test]
async fn test_system_prompt(cx: &mut TestAppContext) {
    let ThreadTest { fake, thread, .. } = setup(cx, TestModel::Fake).await;

    let shell = thread.read_with(cx, |thread, cx| {
        crate::sandboxing::terminal_shell_name(thread.project().read(cx), cx)
    });
    thread.update(cx, |thread, _| thread.add_tool(EchoTool));
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let mut pending_completions = fake.pending_completions();
    assert_eq!(
        pending_completions.len(),
        1,
        "unexpected pending completions: {:?}",
        pending_completions
    );

    let pending_completion = pending_completions.pop().unwrap();
    assert_eq!(pending_completion.messages[0].role, Role::System);

    let system_message = &pending_completion.messages[0];
    let MessageContent::Text(system_prompt) = &system_message.content[0] else {
        panic!("Expected text content");
    };
    assert!(
        system_prompt.contains(&format!("Default Shell: {shell}")),
        "unexpected system message: {:?}",
        system_message
    );
    assert!(
        system_prompt.contains("## Fixing Diagnostics"),
        "unexpected system message: {:?}",
        system_message
    );
}

#[gpui::test]
async fn test_system_prompt_without_tools(cx: &mut TestAppContext) {
    let ThreadTest { fake, thread, .. } = setup(cx, TestModel::Fake).await;

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let mut pending_completions = fake.pending_completions();
    assert_eq!(
        pending_completions.len(),
        1,
        "unexpected pending completions: {:?}",
        pending_completions
    );

    let pending_completion = pending_completions.pop().unwrap();
    assert_eq!(pending_completion.messages[0].role, Role::System);

    let system_message = &pending_completion.messages[0];
    let MessageContent::Text(system_prompt) = &system_message.content[0] else {
        panic!("Expected text content");
    };
    assert!(
        !system_prompt.contains("## Tool Use"),
        "unexpected system message: {:?}",
        system_message
    );
    assert!(
        !system_prompt.contains("## Fixing Diagnostics"),
        "unexpected system message: {:?}",
        system_message
    );
}

#[gpui::test]
async fn test_prompt_caching(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Send initial user message and verify it's cached
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Message 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        completion.messages[1..],
        vec![LanguageModelRequestMessage {
            role: Role::User,
            content: vec!["Message 1".into()],
            cache: true,
            reasoning_details: None,
        }]
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Text("Response to Message 1".into()),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Send another user message and verify only the latest is cached
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Message 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        completion.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Message 1".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec!["Response to Message 1".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Message 2".into()],
                cache: true,
                reasoning_details: None,
            }
        ]
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Text("Response to Message 2".into()),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Simulate a tool call and verify that the latest tool result is cached
    thread.update(cx, |thread, _| thread.add_tool(EchoTool));
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Use the echo tool"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let tool_use = LanguageModelToolUse {
        id: "tool_1".into(),
        name: EchoTool::NAME.into(),
        raw_input: json!({"text": "test"}).to_string(),
        input: language_model::LanguageModelToolUseInput::Json(json!({"text": "test"})),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(tool_use.clone()),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let tool_result = LanguageModelToolResult {
        tool_use_id: "tool_1".into(),
        tool_name: EchoTool::NAME.into(),
        is_error: false,
        content: vec!["test".into()],
        output: Some("test".into()),
        loaded_tools: Vec::new(),
    };
    assert_eq!(
        completion.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Message 1".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec!["Response to Message 1".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Message 2".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec!["Response to Message 2".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Use the echo tool".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![MessageContent::ToolUse(tool_use)],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::ToolResult(tool_result)],
                cache: true,
                reasoning_details: None,
            }
        ]
    );
}

#[gpui::test]
#[cfg_attr(not(feature = "e2e"), ignore)]
async fn test_basic_tool_calls(cx: &mut TestAppContext) {
    let ThreadTest { thread, .. } = setup(cx, TestModel::Sonnet4).await;

    // Test a tool call that's likely to complete *before* streaming stops.
    let events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(EchoTool);
            thread.send(
                ClientUserMessageId::new(),
                ["Now test the echo tool with 'Hello'. Does it work? Say 'Yes' or 'No'."],
                cx,
            )
        })
        .unwrap()
        .collect()
        .await;
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::EndTurn]);

    // Test a tool calls that's likely to complete *after* streaming stops.
    let events = thread
        .update(cx, |thread, cx| {
            thread.remove_tool(&EchoTool::NAME);
            thread.add_tool(DelayTool);
            thread.send(
                ClientUserMessageId::new(),
                [
                    "Now call the delay tool with 200ms.",
                    "When the timer goes off, then you echo the output of the tool.",
                ],
                cx,
            )
        })
        .unwrap()
        .collect()
        .await;
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::EndTurn]);
    thread.update(cx, |thread, _cx| {
        assert!(
            thread
                .last_received_or_pending_message()
                .unwrap()
                .as_agent_message()
                .unwrap()
                .content
                .iter()
                .any(|content| {
                    if let AgentMessageContent::Text(text) = content {
                        text.contains("Ding")
                    } else {
                        false
                    }
                }),
            "{}",
            thread.to_markdown()
        );
    });
}

#[gpui::test]
#[cfg_attr(not(feature = "e2e"), ignore)]
async fn test_streaming_tool_calls(cx: &mut TestAppContext) {
    let ThreadTest { thread, .. } = setup(cx, TestModel::Sonnet4).await;

    // Test a tool call that's likely to complete *before* streaming stops.
    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(WordListTool);
            thread.send(ClientUserMessageId::new(), ["Test the word_list tool."], cx)
        })
        .unwrap();

    let mut saw_partial_tool_use = false;
    while let Some(event) = events.next().await {
        if let Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call))) = event
            && tool_call.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending)
        {
            thread.update(cx, |thread, _cx| {
                // Look for a tool use in the thread's last message
                let message = thread.last_received_or_pending_message().unwrap();
                let agent_message = message.as_agent_message().unwrap();
                let last_content = agent_message.content.last().unwrap();
                if let AgentMessageContent::ToolUse(last_tool_use) = last_content {
                    assert_eq!(last_tool_use.name.as_ref(), "word_list");
                    if !last_tool_use.is_input_complete
                        && last_tool_use
                            .input
                            .as_json()
                            .and_then(|input| input.get("g"))
                            .is_none()
                    {
                        saw_partial_tool_use = true;
                    }
                } else {
                    panic!("last content should be a tool use");
                }
            });
        }
    }

    assert!(
        saw_partial_tool_use,
        "should see at least one partially streamed tool use in the history"
    );
}

#[gpui::test]
async fn test_tool_authorization(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_1".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_2".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_interrupted".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    let tool_call_auth_1 = next_tool_call_authorization(&mut events).await;
    let tool_call_auth_2 = next_tool_call_authorization(&mut events).await;
    let interrupted_tool_call_auth = next_tool_call_authorization(&mut events).await;

    // Approve the first - send "allow" option_id (UI transforms "once" to "allow")
    tool_call_auth_1
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("allow"),
            acp_v2::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();
    cx.run_until_parked();

    // Reject the second - send "deny" option_id directly since Deny is now a button
    tool_call_auth_2
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("deny"),
            acp_v2::PermissionOptionKind::RejectOnce,
        ))
        .unwrap();
    interrupted_tool_call_auth
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new(FOLLOW_UP_PERMISSION_DENIED_OPTION_ID),
            acp_v2::PermissionOptionKind::RejectOnce,
        ))
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    assert_eq!(
        message.content,
        vec![
            language_model::MessageContent::ToolResult(LanguageModelToolResult {
                tool_use_id: "tool_id_1".into(),
                tool_name: ToolRequiringPermission::NAME.into(),
                is_error: false,
                content: vec!["Allowed".into()],
                output: Some("Allowed".into()),
                loaded_tools: Vec::new(),
            }),
            language_model::MessageContent::ToolResult(LanguageModelToolResult {
                tool_use_id: "tool_id_2".into(),
                tool_name: ToolRequiringPermission::NAME.into(),
                is_error: true,
                content: vec!["Permission to run tool denied by user".into()],
                output: Some("Permission to run tool denied by user".into()),
                loaded_tools: Vec::new(),
            }),
            language_model::MessageContent::ToolResult(LanguageModelToolResult {
                tool_use_id: "tool_id_interrupted".into(),
                tool_name: ToolRequiringPermission::NAME.into(),
                is_error: true,
                content: vec!["Permission denied: user sent a follow-up message instead of approving the tool call.".into()],
                output: Some("Permission denied: user sent a follow-up message instead of approving the tool call.".into()),
                loaded_tools: Vec::new(),
            })
        ]
    );

    // Simulate yet another tool call.
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_3".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    // Respond by always allowing tools - send transformed option_id
    // (UI transforms "always:tool_requiring_permission" to "always_allow:tool_requiring_permission")
    let tool_call_auth_3 = next_tool_call_authorization(&mut events).await;
    tool_call_auth_3
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("always_allow:tool_requiring_permission"),
            acp_v2::PermissionOptionKind::AllowAlways,
        ))
        .unwrap();
    cx.run_until_parked();
    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    assert_eq!(
        message.content,
        vec![language_model::MessageContent::ToolResult(
            LanguageModelToolResult {
                tool_use_id: "tool_id_3".into(),
                tool_name: ToolRequiringPermission::NAME.into(),
                is_error: false,
                content: vec!["Allowed".into()],
                output: Some("Allowed".into()),
                loaded_tools: Vec::new(),
            }
        )]
    );

    // Simulate a final tool call, ensuring we don't trigger authorization.
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_4".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();
    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    assert_eq!(
        message.content,
        vec![language_model::MessageContent::ToolResult(
            LanguageModelToolResult {
                tool_use_id: "tool_id_4".into(),
                tool_name: ToolRequiringPermission::NAME.into(),
                is_error: false,
                content: vec!["Allowed".into()],
                output: Some("Allowed".into()),
                loaded_tools: Vec::new(),
            }
        )]
    );
}

#[gpui::test]
async fn test_tool_hallucination(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_1".into(),
            name: "nonexistent_tool".into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    let tool_call = expect_tool_call(&mut events).await;
    assert_eq!(
        tool_call.title,
        MaybeUndefined::Value("nonexistent_tool".into())
    );
    assert_eq!(
        tool_call.status,
        MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending)
    );
    let update = expect_tool_call_update_fields(&mut events).await;
    assert_eq!(
        update.status,
        MaybeUndefined::Value(acp_v2::ToolCallStatus::Failed)
    );
}

/// Regression test: some providers (confirmed on Bedrock Mantle/GPT-5.x)
/// reset their raw `tool_use` id counter every request/response cycle, so
/// the same id (e.g. `call_1`) can recur within one turn. Used verbatim as
/// the ACP id, this let a later tool call overwrite an earlier, unrelated
/// one in `AcpThread::upsert_tool_call`.
#[gpui::test]
async fn test_tool_call_id_scoped_per_completion_request(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(EchoTool);
    });

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Use the echo tool twice"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "call_1".into(),
            name: EchoTool::NAME.into(),
            raw_input: json!({"text": "first"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "first"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    let first_tool_call = next_tool_call(&mut events).await;
    cx.run_until_parked();

    // Same turn, second cycle: the id counter has reset, so "call_1" recurs
    // for a different tool call.
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "call_1".into(),
            name: EchoTool::NAME.into(),
            raw_input: json!({"text": "second"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "second"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    let second_tool_call = next_tool_call(&mut events).await;
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);
    events.collect::<Vec<_>>().await;

    assert_ne!(
        first_tool_call.tool_call_id, second_tool_call.tool_call_id,
        "raw tool_use ids that recur across separate completion requests within the same turn \
         must map to distinct ACP tool call ids, otherwise the second tool call would overwrite \
         the first instead of appearing as a new entry"
    );
}

/// Same bug as `test_tool_call_id_scoped_per_completion_request`, but
/// exercised through persistence and `Thread::replay()` instead of live
/// streaming.
#[gpui::test]
async fn test_replayed_tool_call_ids_scoped_across_messages(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        project_context,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(EchoTool);
    });

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Use the echo tool"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "call_1".into(),
            name: EchoTool::NAME.into(),
            raw_input: json!({"text": "first"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "first"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();
    fake.send_last_text(&model, "Done with first");
    fake.end_last(&model);
    cx.run_until_parked();

    // Different turn: the id counter has reset, so "call_1" recurs in a
    // different `AgentMessage`.
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Use the echo tool again"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "call_1".into(),
            name: EchoTool::NAME.into(),
            raw_input: json!({"text": "second"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "second"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();
    fake.send_last_text(&model, "Done with second");
    fake.end_last(&model);
    cx.run_until_parked();

    let db_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;

    cx.update(|cx| {
        LanguageModelRegistry::test(cx);
    });
    let restored = cx.update(|cx| {
        let thread = thread.read(cx);
        let project = thread.project.clone();
        let context_server_registry = thread.context_server_registry.clone();
        let templates = thread.templates.clone();
        cx.new(|cx| {
            Thread::from_db(
                acp_v2::SessionId::new("restored"),
                db_thread,
                project,
                project_context.clone(),
                context_server_registry,
                templates,
                cx,
            )
        })
    });
    restored.update(cx, |thread, _cx| {
        thread.add_tool(EchoTool);
    });

    let mut replay_events = restored.update(cx, |thread, cx| thread.replay(cx));
    let mut tool_call_ids = Vec::new();
    while let Some(event) = replay_events.next().await {
        if let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call)) =
            event.unwrap()
            && tool_call.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending)
        {
            tool_call_ids.push(tool_call.tool_call_id);
        }
    }

    assert_eq!(
        tool_call_ids.len(),
        2,
        "expected one replayed tool call per message"
    );
    assert_ne!(
        tool_call_ids[0], tool_call_ids[1],
        "raw tool_use ids that recur across separate AgentMessages must map to distinct ACP \
         tool call ids when replayed from a persisted thread, otherwise the second tool call \
         would overwrite the first instead of appearing as a new entry"
    );
}

async fn expect_tool_call(
    events: &mut UnboundedReceiver<Result<ThreadEvent>>,
) -> acp_v2::ToolCallUpdate {
    let event = events
        .next()
        .await
        .expect("no tool call authorization event received")
        .unwrap();
    match event {
        ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call)) => tool_call,
        event => {
            panic!("Unexpected event {event:?}");
        }
    }
}

/// Like [`expect_tool_call`], but skips other events until a pending tool update
/// appears -- useful across multiple request/response cycles in one turn.
async fn next_tool_call(
    events: &mut UnboundedReceiver<Result<ThreadEvent>>,
) -> acp_v2::ToolCallUpdate {
    loop {
        let event = events
            .next()
            .await
            .expect("no tool call event received")
            .unwrap();
        if let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call)) = event
            && tool_call.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending)
        {
            return tool_call;
        }
    }
}

async fn expect_tool_call_update_fields(
    events: &mut UnboundedReceiver<Result<ThreadEvent>>,
) -> acp_v2::ToolCallUpdate {
    let event = events
        .next()
        .await
        .expect("no tool call authorization event received")
        .unwrap();
    match event {
        ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) => update,
        event => {
            panic!("Unexpected event {event:?}");
        }
    }
}

async fn next_tool_call_authorization(
    events: &mut UnboundedReceiver<Result<ThreadEvent>>,
) -> ToolCallAuthorization {
    loop {
        let event = events
            .next()
            .await
            .expect("no tool call authorization event received")
            .unwrap();
        if let ThreadEvent::ToolCallAuthorization(tool_call_authorization) = event {
            let permission_kinds = tool_call_authorization
                .options
                .first_option_of_kind(acp_v2::PermissionOptionKind::AllowAlways)
                .map(|option| option.kind.clone());
            let allow_once = tool_call_authorization
                .options
                .first_option_of_kind(acp_v2::PermissionOptionKind::AllowOnce)
                .map(|option| option.kind.clone());

            assert_eq!(
                permission_kinds,
                Some(acp_v2::PermissionOptionKind::AllowAlways)
            );
            assert_eq!(allow_once, Some(acp_v2::PermissionOptionKind::AllowOnce));
            return tool_call_authorization;
        }
    }
}

#[test]
fn test_permission_options_terminal_with_pattern() {
    let permission_options = ToolPermissionContext::new(
        TerminalTool::NAME,
        vec!["cargo build --release".to_string()],
    )
    .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    assert_eq!(choices.len(), 3);
    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for terminal"));
    assert!(labels.contains(&"Always for `cargo build` commands"));
    assert!(labels.contains(&"Only this time"));
}

#[test]
fn test_permission_options_terminal_command_with_flag_second_token() {
    let permission_options =
        ToolPermissionContext::new(TerminalTool::NAME, vec!["ls -la".to_string()])
            .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    assert_eq!(choices.len(), 3);
    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for terminal"));
    assert!(labels.contains(&"Always for `ls` commands"));
    assert!(labels.contains(&"Only this time"));
}

#[test]
fn test_permission_options_terminal_single_word_command() {
    let permission_options =
        ToolPermissionContext::new(TerminalTool::NAME, vec!["whoami".to_string()])
            .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    assert_eq!(choices.len(), 3);
    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for terminal"));
    assert!(labels.contains(&"Always for `whoami` commands"));
    assert!(labels.contains(&"Only this time"));
}

#[test]
fn test_permission_options_edit_file_with_path_pattern() {
    let permission_options =
        ToolPermissionContext::new(EditFileTool::NAME, vec!["src/main.rs".to_string()])
            .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for edit file"));
    assert!(labels.contains(&"Always for `src/`"));
}

#[test]
fn test_permission_options_fetch_with_domain_pattern() {
    let permission_options =
        ToolPermissionContext::new(FetchTool::NAME, vec!["https://docs.rs/gpui".to_string()])
            .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for fetch"));
    assert!(labels.contains(&"Always for `docs.rs`"));
}

#[test]
fn test_permission_options_without_pattern() {
    let permission_options = ToolPermissionContext::new(
        TerminalTool::NAME,
        vec!["./deploy.sh --production".to_string()],
    )
    .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    assert_eq!(choices.len(), 2);
    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for terminal"));
    assert!(labels.contains(&"Only this time"));
    assert!(!labels.iter().any(|label| label.contains("commands")));
}

#[test]
fn test_permission_options_symlink_target_are_flat_once_only() {
    let permission_options =
        ToolPermissionContext::symlink_target(EditFileTool::NAME, vec!["/outside/file.txt".into()])
            .build_permission_options();

    let PermissionOptions::Flat(options) = permission_options else {
        panic!("Expected flat permission options for symlink target authorization");
    };

    assert_eq!(options.len(), 2);
    assert!(options.iter().any(|option| {
        option.option_id.0.as_ref() == "allow"
            && option.kind == acp_v2::PermissionOptionKind::AllowOnce
    }));
    assert!(options.iter().any(|option| {
        option.option_id.0.as_ref() == "deny"
            && option.kind == acp_v2::PermissionOptionKind::RejectOnce
    }));
}

#[test]
fn test_permission_option_ids_for_terminal() {
    let permission_options = ToolPermissionContext::new(
        TerminalTool::NAME,
        vec!["cargo build --release".to_string()],
    )
    .build_permission_options();

    let PermissionOptions::Dropdown(choices) = permission_options else {
        panic!("Expected dropdown permission options");
    };

    // Expect 3 choices: always-tool, always-pattern, once
    assert_eq!(choices.len(), 3);

    // First two choices both use the tool-level option IDs
    assert_eq!(
        choices[0].allow.option_id.0.as_ref(),
        "always_allow:terminal"
    );
    assert_eq!(choices[0].deny.option_id.0.as_ref(), "always_deny:terminal");
    assert!(choices[0].sub_patterns.is_empty());

    assert_eq!(
        choices[1].allow.option_id.0.as_ref(),
        "always_allow:terminal"
    );
    assert_eq!(choices[1].deny.option_id.0.as_ref(), "always_deny:terminal");
    assert_eq!(choices[1].sub_patterns, vec!["^cargo\\s+build(\\s|$)"]);

    // Third choice is the one-time allow/deny
    assert_eq!(choices[2].allow.option_id.0.as_ref(), "allow");
    assert_eq!(choices[2].deny.option_id.0.as_ref(), "deny");
    assert!(choices[2].sub_patterns.is_empty());
}

#[test]
fn test_permission_options_terminal_pipeline_produces_dropdown_with_patterns() {
    let permission_options = ToolPermissionContext::new(
        TerminalTool::NAME,
        vec!["cargo test 2>&1 | tail".to_string()],
    )
    .build_permission_options();

    let PermissionOptions::DropdownWithPatterns {
        choices,
        patterns,
        tool_name,
    } = permission_options
    else {
        panic!("Expected DropdownWithPatterns permission options for pipeline command");
    };

    assert_eq!(tool_name, TerminalTool::NAME);

    // Should have "Always for terminal" and "Only this time" choices
    assert_eq!(choices.len(), 2);
    let labels: Vec<&str> = choices
        .iter()
        .map(|choice| choice.allow.name.as_ref())
        .collect();
    assert!(labels.contains(&"Always for terminal"));
    assert!(labels.contains(&"Only this time"));

    // Should have per-command patterns for "cargo test" and "tail"
    assert_eq!(patterns.len(), 2);
    let pattern_names: Vec<&str> = patterns.iter().map(|cp| cp.display_name.as_str()).collect();
    assert!(pattern_names.contains(&"cargo test"));
    assert!(pattern_names.contains(&"tail"));

    // Verify patterns are valid regex patterns
    let regex_patterns: Vec<&str> = patterns.iter().map(|cp| cp.pattern.as_str()).collect();
    assert!(regex_patterns.contains(&"^cargo\\s+test(\\s|$)"));
    assert!(regex_patterns.contains(&"^tail\\b"));
}

#[test]
fn test_permission_options_terminal_pipeline_with_chaining() {
    let permission_options = ToolPermissionContext::new(
        TerminalTool::NAME,
        vec!["npm install && npm test | tail".to_string()],
    )
    .build_permission_options();

    let PermissionOptions::DropdownWithPatterns { patterns, .. } = permission_options else {
        panic!("Expected DropdownWithPatterns for chained pipeline command");
    };

    // With subcommand-aware patterns, "npm install" and "npm test" are distinct
    assert_eq!(patterns.len(), 3);
    let pattern_names: Vec<&str> = patterns.iter().map(|cp| cp.display_name.as_str()).collect();
    assert!(pattern_names.contains(&"npm install"));
    assert!(pattern_names.contains(&"npm test"));
    assert!(pattern_names.contains(&"tail"));
}

#[gpui::test]
#[cfg_attr(not(feature = "e2e"), ignore)]
async fn test_concurrent_tool_calls(cx: &mut TestAppContext) {
    let ThreadTest { thread, .. } = setup(cx, TestModel::Sonnet4).await;

    // Test concurrent tool calls with different delay times
    let events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(DelayTool);
            thread.send(
                ClientUserMessageId::new(),
                [
                    "Call the delay tool twice in the same message.",
                    "Once with 100ms. Once with 300ms.",
                    "When both timers are complete, describe the outputs.",
                ],
                cx,
            )
        })
        .unwrap()
        .collect()
        .await;

    let stop_reasons = stop_events(events);
    assert_eq!(stop_reasons, vec![acp_v2::StopReason::EndTurn]);

    thread.update(cx, |thread, _cx| {
        let last_message = thread.last_received_or_pending_message().unwrap();
        let agent_message = last_message.as_agent_message().unwrap();
        let text = agent_message
            .content
            .iter()
            .filter_map(|content| {
                if let AgentMessageContent::Text(text) = content {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<String>();

        assert!(text.contains("Ding"));
    });
}

#[gpui::test]
async fn test_profiles(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(DelayTool);
        thread.add_tool(EchoTool);
        thread.add_tool(InfiniteTool);
    });

    // Override profiles and wait for settings to be loaded.
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "profiles": {
                    "test-1": {
                        "name": "Test Profile 1",
                        "tools": {
                            EchoTool::NAME: true,
                            DelayTool::NAME: true,
                        }
                    },
                    "test-2": {
                        "name": "Test Profile 2",
                        "tools": {
                            InfiniteTool::NAME: true,
                        }
                    }
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();

    // Test that test-1 profile (default) has echo and delay tools
    thread
        .update(cx, |thread, cx| {
            thread.set_profile(AgentProfileId("test-1".into()), cx);
            thread.send(ClientUserMessageId::new(), ["test"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let mut pending_completions = fake.pending_completions();
    assert_eq!(pending_completions.len(), 1);
    let completion = pending_completions.pop().unwrap();
    let tool_names: Vec<String> = completion
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert_eq!(tool_names, vec![DelayTool::NAME, EchoTool::NAME]);
    fake.end_last(&model);

    // Switch to test-2 profile, and verify that it has only the infinite tool.
    thread
        .update(cx, |thread, cx| {
            thread.set_profile(AgentProfileId("test-2".into()), cx);
            thread.send(ClientUserMessageId::new(), ["test2"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let mut pending_completions = fake.pending_completions();
    assert_eq!(pending_completions.len(), 1);
    let completion = pending_completions.pop().unwrap();
    let tool_names: Vec<String> = completion
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert_eq!(tool_names, vec![InfiniteTool::NAME]);
}

#[gpui::test]
async fn test_mcp_tools(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        context_server_store,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Override profiles and wait for settings to be loaded.
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "tool_permissions": { "default": "allow" },
                "profiles": {
                    "test": {
                        "name": "Test Profile",
                        "enable_all_context_servers": true,
                        "tools": {
                            EchoTool::NAME: true,
                        }
                    },
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();
    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("test".into()), cx)
    });

    let mut mcp_tool_calls = setup_context_server(
        "test_server",
        vec![context_server::types::Tool {
            name: "echo".into(),
            title: None,
            description: None,
            input_schema: EchoTool::input_schema().to_value(),
            output_schema: None,
            annotations: None,
        }],
        &context_server_store,
        cx,
    );

    let events = thread.update(cx, |thread, cx| {
        thread
            .send(ClientUserMessageId::new(), ["Hey"], cx)
            .unwrap()
    });
    cx.run_until_parked();

    // Simulate the model calling the MCP tool.
    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(tool_names_for_completion(&completion), vec!["echo"]);
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "echo".into(),
            raw_input: json!({"text": "test"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "test"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let (tool_call_params, tool_call_response) = mcp_tool_calls.next().await.unwrap();
    assert_eq!(tool_call_params.name, "echo");
    assert_eq!(tool_call_params.arguments, Some(json!({"text": "test"})));
    tool_call_response
        .send(context_server::types::CallToolResponse {
            content: vec![context_server::types::ToolResponseContent::Text {
                text: "test".into(),
            }],
            is_error: None,
            meta: None,
            structured_content: None,
        })
        .unwrap();
    cx.run_until_parked();

    assert_eq!(tool_names_for_completion(&completion), vec!["echo"]);
    fake.send_last_text(&model, "Done!");
    fake.end_last(&model);
    events.collect::<Vec<_>>().await;

    // Send again after adding the echo tool, ensuring the name collision is resolved.
    let events = thread.update(cx, |thread, cx| {
        thread.add_tool(EchoTool);
        thread.send(ClientUserMessageId::new(), ["Go"], cx).unwrap()
    });
    cx.run_until_parked();
    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        tool_names_for_completion(&completion),
        vec!["echo", "test_server_echo"]
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_2".into(),
            name: "test_server_echo".into(),
            raw_input: json!({"text": "mcp"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "mcp"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_3".into(),
            name: "echo".into(),
            raw_input: json!({"text": "native"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "native"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let (tool_call_params, tool_call_response) = mcp_tool_calls.next().await.unwrap();
    assert_eq!(tool_call_params.name, "echo");
    assert_eq!(tool_call_params.arguments, Some(json!({"text": "mcp"})));
    tool_call_response
        .send(context_server::types::CallToolResponse {
            content: vec![context_server::types::ToolResponseContent::Text { text: "mcp".into() }],
            is_error: None,
            meta: None,
            structured_content: None,
        })
        .unwrap();
    cx.run_until_parked();

    // Ensure the tool results were inserted with the correct names.
    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        completion.messages.last().unwrap().content,
        vec![
            MessageContent::ToolResult(LanguageModelToolResult {
                tool_use_id: "tool_3".into(),
                tool_name: "echo".into(),
                is_error: false,
                content: vec!["native".into()],
                output: Some("native".into()),
                loaded_tools: Vec::new(),
            },),
            MessageContent::ToolResult(LanguageModelToolResult {
                tool_use_id: "tool_2".into(),
                tool_name: "test_server_echo".into(),
                is_error: false,
                content: vec!["mcp".into()],
                output: Some("mcp".into()),
                loaded_tools: Vec::new(),
            },),
        ]
    );
    fake.end_last(&model);
    events.collect::<Vec<_>>().await;
}

#[gpui::test]
async fn test_mcp_tool_names_are_sanitized_for_providers(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        context_server_store,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;

    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "tool_permissions": { "default": "allow" },
                "profiles": {
                    "test": {
                        "name": "Test Profile",
                        "enable_all_context_servers": true,
                    },
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();
    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("test".into()), cx)
    });

    let mut mcp_tool_calls = setup_context_server(
        "Superluminal",
        vec![context_server::types::Tool {
            name: "snake_case.PascalCase".into(),
            title: None,
            description: None,
            input_schema: json!({"type": "object", "properties": {}}),
            output_schema: None,
            annotations: None,
        }],
        &context_server_store,
        cx,
    );

    let events = thread.update(cx, |thread, cx| {
        thread
            .send(ClientUserMessageId::new(), ["Use the MCP tool"], cx)
            .unwrap()
    });
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        tool_names_for_completion(&completion),
        vec!["snake_case_PascalCase"]
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "snake_case_PascalCase".into(),
            raw_input: json!({}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let (tool_call_params, tool_call_response) = mcp_tool_calls.next().await.unwrap();
    assert_eq!(tool_call_params.name, "snake_case.PascalCase");
    tool_call_response
        .send(context_server::types::CallToolResponse {
            content: vec![context_server::types::ToolResponseContent::Text {
                text: "done".into(),
            }],
            is_error: None,
            meta: None,
            structured_content: None,
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Done!");
    fake.end_last(&model);
    events.collect::<Vec<_>>().await;
}

#[gpui::test]
async fn test_mcp_tool_multi_content_response(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        context_server_store,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;
    fake.update_model("fake", |model| model.supports_images = true);
    thread.update(cx, |thread, cx| {
        thread.refresh_model(&model.provider_id, cx)
    });

    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "tool_permissions": { "default": "allow" },
                "profiles": {
                    "test": {
                        "name": "Test Profile",
                        "enable_all_context_servers": true,
                        "tools": {}
                    },
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();
    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("test".into()), cx)
    });

    let mut mcp_tool_calls = setup_context_server(
        "screenshot_server",
        vec![context_server::types::Tool {
            name: "screenshot".into(),
            title: None,
            description: None,
            input_schema: json!({"type": "object", "properties": {}}),
            output_schema: None,
            annotations: None,
        }],
        &context_server_store,
        cx,
    );

    let events = thread.update(cx, |thread, cx| {
        thread
            .send(ClientUserMessageId::new(), ["Take a screenshot"], cx)
            .unwrap()
    });
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "screenshot".into(),
            raw_input: json!({}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();
    let _ = completion;

    let (tool_call_params, tool_call_response) = mcp_tool_calls.next().await.unwrap();
    assert_eq!(tool_call_params.name, "screenshot");
    let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    tool_call_response
        .send(context_server::types::CallToolResponse {
            content: vec![
                context_server::types::ToolResponseContent::Text {
                    text: "Some text".into(),
                },
                context_server::types::ToolResponseContent::Image {
                    data: image_data.into(),
                    mime_type: "image/png".into(),
                },
                context_server::types::ToolResponseContent::Text {
                    text: "Some more text".into(),
                },
            ],
            is_error: None,
            meta: None,
            structured_content: None,
        })
        .unwrap();
    cx.run_until_parked();

    // Verify the tool result round-trips back to the model as a multi-part Vec.
    let completion = fake.pending_completions().pop().unwrap();
    let tool_result = completion
        .messages
        .last()
        .unwrap()
        .content
        .iter()
        .find_map(|c| match c {
            MessageContent::ToolResult(r) => Some(r.clone()),
            _ => None,
        })
        .expect("expected a tool result");
    assert_eq!(tool_result.tool_use_id, "tool_1".into());
    assert_eq!(tool_result.content.len(), 3);
    assert_eq!(
        tool_result.content[0],
        language_model::LanguageModelToolResultContent::Text(Arc::from("Some text"))
    );
    let expected_image =
        language_model::LanguageModelImage::from_base64_image(image_data, "image/png")
            .expect("image conversion should not error")
            .expect("image conversion should succeed");
    assert_eq!(
        tool_result.content[0],
        language_model::LanguageModelToolResultContent::Text(Arc::from("Some text"))
    );
    assert_eq!(
        tool_result.content[1],
        language_model::LanguageModelToolResultContent::Image(expected_image)
    );
    assert_eq!(
        tool_result.content[2],
        language_model::LanguageModelToolResultContent::Text(Arc::from("Some more text"))
    );
    fake.end_last(&model);
    events.collect::<Vec<_>>().await;
}

#[gpui::test]
async fn test_mcp_tool_result_displayed_when_server_disconnected(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        context_server_store,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Setup settings to allow MCP tools
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "always_allow_tool_actions": true,
                "profiles": {
                    "test": {
                        "name": "Test Profile",
                        "enable_all_context_servers": true,
                        "tools": {}
                    },
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();
    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("test".into()), cx)
    });

    // Setup a context server with a tool
    let mut mcp_tool_calls = setup_context_server(
        "github_server",
        vec![context_server::types::Tool {
            name: "issue_read".into(),
            title: None,
            description: Some("Read a GitHub issue".into()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "issue_url": { "type": "string" }
                }
            }),
            output_schema: None,
            annotations: None,
        }],
        &context_server_store,
        cx,
    );

    // Send a message and have the model call the MCP tool
    let events = thread.update(cx, |thread, cx| {
        thread
            .send(ClientUserMessageId::new(), ["Read issue #47404"], cx)
            .unwrap()
    });
    cx.run_until_parked();

    // Verify the MCP tool is available to the model
    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        tool_names_for_completion(&completion),
        vec!["issue_read"],
        "MCP tool should be available"
    );

    // Simulate the model calling the MCP tool
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "issue_read".into(),
            raw_input: json!({"issue_url": "https://github.com/zed-industries/zed/issues/47404"})
                .to_string(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"issue_url": "https://github.com/zed-industries/zed/issues/47404"}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // The MCP server receives the tool call and responds with content
    let expected_tool_output = "Issue #47404: Tool call results are cleared upon app close";
    let (tool_call_params, tool_call_response) = mcp_tool_calls.next().await.unwrap();
    assert_eq!(tool_call_params.name, "issue_read");
    tool_call_response
        .send(context_server::types::CallToolResponse {
            content: vec![context_server::types::ToolResponseContent::Text {
                text: expected_tool_output.into(),
            }],
            is_error: None,
            meta: None,
            structured_content: None,
        })
        .unwrap();
    cx.run_until_parked();

    // After tool completes, the model continues with a new completion request
    // that includes the tool results. We need to respond to this.
    let _completion = fake.pending_completions().pop().unwrap();
    fake.send_last_text(&model, "I found the issue!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);
    events.collect::<Vec<_>>().await;

    // Verify the tool result is stored in the thread by checking the markdown output.
    // The tool result is in the first assistant message (not the last one, which is
    // the model's response after the tool completed).
    thread.update(cx, |thread, _cx| {
        let markdown = thread.to_markdown();
        assert!(
            markdown.contains("**Tool Result**: issue_read"),
            "Thread should contain tool result header"
        );
        assert!(
            markdown.contains(expected_tool_output),
            "Thread should contain tool output: {}",
            expected_tool_output
        );
    });

    // Simulate app restart: disconnect the MCP server.
    // After restart, the MCP server won't be connected yet when the thread is replayed.
    context_server_store.update(cx, |store, cx| {
        let _ = store.stop_server(&ContextServerId("github_server".into()), cx);
    });
    cx.run_until_parked();

    // Replay the thread (this is what happens when loading a saved thread)
    let mut replay_events = thread.update(cx, |thread, cx| thread.replay(cx));

    let mut found_tool_call = None;
    let mut found_tool_call_update_with_output = None;
    // The ACP id is scoped by message index (see `scoped_tool_call_id`), so
    // capture it instead of assuming it matches the raw provider id.
    let mut tool_call_id = None;

    while let Some(event) = replay_events.next().await {
        let event = event.unwrap();
        match &event {
            ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tc))
                if tc.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending) =>
            {
                tool_call_id = Some(tc.tool_call_id.clone());
                found_tool_call = Some(tc.clone());
            }
            ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update))
                if tool_call_id.as_ref() == Some(&update.tool_call_id) =>
            {
                if update.raw_output.is_value() {
                    found_tool_call_update_with_output = Some(update.clone());
                }
            }
            _ => {}
        }
    }

    // The tool call should be found
    assert!(
        found_tool_call.is_some(),
        "Tool call should be emitted during replay"
    );

    assert!(
        found_tool_call_update_with_output.is_some(),
        "ToolCallUpdate with raw_output should be emitted even when MCP server is disconnected."
    );

    let update = found_tool_call_update_with_output.unwrap();
    assert_eq!(
        update.raw_output,
        MaybeUndefined::Value(expected_tool_output.into()),
        "raw_output should contain the saved tool result"
    );

    // Also verify the status is correct (completed, not failed)
    assert_eq!(
        update.status,
        MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed),
        "Tool call status should reflect the original completion status"
    );
}

#[gpui::test]
async fn test_mcp_tool_truncation(cx: &mut TestAppContext) {
    let ThreadTest {
        fake,
        thread,
        context_server_store,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Set up a profile with all tools enabled
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "profiles": {
                    "test": {
                        "name": "Test Profile",
                        "enable_all_context_servers": true,
                        "tools": {
                            EchoTool::NAME: true,
                            DelayTool::NAME: true,
                            WordListTool::NAME: true,
                            ToolRequiringPermission::NAME: true,
                            InfiniteTool::NAME: true,
                        }
                    },
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();

    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("test".into()), cx);
        thread.add_tool(EchoTool);
        thread.add_tool(DelayTool);
        thread.add_tool(WordListTool);
        thread.add_tool(ToolRequiringPermission);
        thread.add_tool(InfiniteTool);
    });

    // Set up multiple context servers with some overlapping tool names
    let _server1_calls = setup_context_server(
        "xxx",
        vec![
            context_server::types::Tool {
                name: "echo".into(), // Conflicts with native EchoTool
                title: None,
                description: None,
                input_schema: EchoTool::input_schema().to_value(),
                output_schema: None,
                annotations: None,
            },
            context_server::types::Tool {
                name: "unique_tool_1".into(),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
        ],
        &context_server_store,
        cx,
    );

    let _server2_calls = setup_context_server(
        "yyy",
        vec![
            context_server::types::Tool {
                name: "echo".into(), // Also conflicts with native EchoTool
                title: None,
                description: None,
                input_schema: EchoTool::input_schema().to_value(),
                output_schema: None,
                annotations: None,
            },
            context_server::types::Tool {
                name: "unique_tool_2".into(),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
            context_server::types::Tool {
                name: "a".repeat(MAX_TOOL_NAME_LENGTH - 2),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
            context_server::types::Tool {
                name: "b".repeat(MAX_TOOL_NAME_LENGTH - 1),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
        ],
        &context_server_store,
        cx,
    );
    let _server3_calls = setup_context_server(
        "zzz",
        vec![
            context_server::types::Tool {
                name: "a".repeat(MAX_TOOL_NAME_LENGTH - 2),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
            context_server::types::Tool {
                name: "b".repeat(MAX_TOOL_NAME_LENGTH - 1),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
            context_server::types::Tool {
                name: "c".repeat(MAX_TOOL_NAME_LENGTH + 1),
                title: None,
                description: None,
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
            },
        ],
        &context_server_store,
        cx,
    );

    // Server with spaces in name - tests snake_case conversion for API compatibility
    let _server4_calls = setup_context_server(
        "Azure DevOps",
        vec![context_server::types::Tool {
            name: "echo".into(), // Also conflicts - will be disambiguated as azure_dev_ops_echo
            title: None,
            description: None,
            input_schema: EchoTool::input_schema().to_value(),
            output_schema: None,
            annotations: None,
        }],
        &context_server_store,
        cx,
    );

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Go"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        tool_names_for_completion(&completion),
        vec![
            "azure_dev_ops_echo",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "delay",
            "echo",
            "infinite",
            "tool_requiring_permission",
            "unique_tool_1",
            "unique_tool_2",
            "word_list",
            "xxx_echo",
            "y_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "yyy_echo",
            "z_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ]
    );
}

#[gpui::test]
#[cfg_attr(not(feature = "e2e"), ignore)]
async fn test_cancellation(cx: &mut TestAppContext) {
    let ThreadTest { thread, .. } = setup(cx, TestModel::Sonnet4).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(InfiniteTool);
            thread.add_tool(EchoTool);
            thread.send(
                ClientUserMessageId::new(),
                ["Call the echo tool, then call the infinite tool, then explain their output"],
                cx,
            )
        })
        .unwrap();

    // Wait until both tools are called.
    let mut expected_tools = vec!["Echo", "Infinite Tool"];
    let mut echo_id = None;
    let mut echo_completed = false;
    while let Some(event) = events.next().await {
        match event.unwrap() {
            ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call))
                if tool_call.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending) =>
            {
                assert_eq!(
                    tool_call.title,
                    MaybeUndefined::Value(expected_tools.remove(0).into())
                );
                if tool_call.title.value().map(String::as_str) == Some("Echo") {
                    echo_id = Some(tool_call.tool_call_id);
                }
            }
            ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(
                acp_v2::ToolCallUpdate {
                    tool_call_id,
                    status: MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed),
                    ..
                },
            )) if Some(&tool_call_id) == echo_id.as_ref() => {
                echo_completed = true;
            }
            _ => {}
        }

        if expected_tools.is_empty() && echo_completed {
            break;
        }
    }

    // Cancel the current send and ensure that the event stream is closed, even
    // if one of the tools is still running.
    thread.update(cx, |thread, cx| thread.cancel(cx)).await;
    let events = events.collect::<Vec<_>>().await;
    let last_event = events.last();
    assert!(
        matches!(
            last_event,
            Some(Ok(ThreadEvent::Stop(acp_v2::StopReason::Cancelled)))
        ),
        "unexpected event {last_event:?}"
    );

    // Ensure we can still send a new message after cancellation.
    let events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Testing: reply with 'Hello' then stop."],
                cx,
            )
        })
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    thread.update(cx, |thread, _cx| {
        let message = thread.last_received_or_pending_message().unwrap();
        let agent_message = message.as_agent_message().unwrap();
        assert_eq!(
            agent_message.content,
            vec![AgentMessageContent::Text("Hello".to_string())]
        );
    });
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::EndTurn]);
}

#[gpui::test]
async fn test_terminal_tool_cancellation_captures_output(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    always_allow_tools(cx);
    disable_sandboxing(cx);

    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));
    let handle = environment.terminal_handle.clone().unwrap();

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(crate::TerminalTool::new(
                thread.project().clone(),
                environment,
            ));
            thread.send(ClientUserMessageId::new(), ["run a command"], cx)
        })
        .unwrap();

    cx.run_until_parked();

    // Simulate the model calling the terminal tool
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "terminal_tool_1".into(),
            name: TerminalTool::NAME.into(),
            raw_input: r#"{"command": "sleep 1000", "cd": "."}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"command": "sleep 1000", "cd": "."}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    // Wait for the terminal tool to start running
    wait_for_terminal_tool_started(&mut events, cx).await;

    // Cancel the thread while the terminal is running
    thread.update(cx, |thread, cx| thread.cancel(cx)).detach();

    // Collect remaining events, driving the executor to let cancellation complete
    let remaining_events = collect_events_until_stop(&mut events, cx).await;

    // Verify the terminal was killed
    assert!(
        handle.was_killed(),
        "expected terminal handle to be killed on cancellation"
    );

    // Verify we got a cancellation stop event
    assert_eq!(
        stop_events(remaining_events),
        vec![acp_v2::StopReason::Cancelled],
    );

    // Verify the tool result contains the terminal output, not just "Tool canceled by user"
    thread.update(cx, |thread, _cx| {
        let message = thread.last_received_or_pending_message().unwrap();
        let agent_message = message.as_agent_message().unwrap();

        let tool_use = agent_message
            .content
            .iter()
            .find_map(|content| match content {
                AgentMessageContent::ToolUse(tool_use) => Some(tool_use),
                _ => None,
            })
            .expect("expected tool use in agent message");

        let tool_result = agent_message
            .tool_results
            .get(&tool_use.id)
            .expect("expected tool result");

        let result_text = tool_result.text_contents();

        // "partial output" comes from FakeTerminalHandle's output field
        assert!(
            result_text.contains("partial output"),
            "expected tool result to contain terminal output, got: {result_text}"
        );
        // Match the actual format from process_content in terminal_tool.rs
        assert!(
            result_text.contains("The user stopped this command"),
            "expected tool result to indicate user stopped, got: {result_text}"
        );
    });

    // Verify we can send a new message after cancellation
    verify_thread_recovery(&thread, &fake, cx).await;
}

#[gpui::test]
async fn test_cancellation_aware_tool_responds_to_cancellation(cx: &mut TestAppContext) {
    // This test verifies that tools which properly handle cancellation via
    // `event_stream.cancelled_by_user()` (like edit_file_tool) respond promptly
    // to cancellation and report that they were cancelled.
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    always_allow_tools(cx);

    let (tool, was_cancelled) = CancellationAwareTool::new();

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(tool);
            thread.send(
                ClientUserMessageId::new(),
                ["call the cancellation aware tool"],
                cx,
            )
        })
        .unwrap();

    cx.run_until_parked();

    // Simulate the model calling the cancellation-aware tool
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "cancellation_aware_1".into(),
            name: "cancellation_aware".into(),
            raw_input: r#"{}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    cx.run_until_parked();

    // Wait for the tool call to be reported
    let mut tool_started = false;
    let deadline = cx.executor().num_cpus() * 100;
    for _ in 0..deadline {
        cx.run_until_parked();

        while let Some(Some(event)) = events.next().now_or_never() {
            if let Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call))) =
                &event
            {
                if tool_call.title.value().map(String::as_str) == Some("Cancellation Aware Tool") {
                    tool_started = true;
                    break;
                }
            }
        }

        if tool_started {
            break;
        }

        cx.background_executor
            .timer(Duration::from_millis(10))
            .await;
    }
    assert!(tool_started, "expected cancellation aware tool to start");

    // Cancel the thread and wait for it to complete
    let cancel_task = thread.update(cx, |thread, cx| thread.cancel(cx));

    // The cancel task should complete promptly because the tool handles cancellation
    let timeout = cx.background_executor.timer(Duration::from_secs(5));
    futures::select! {
        _ = cancel_task.fuse() => {}
        _ = timeout.fuse() => {
            panic!("cancel task timed out - tool did not respond to cancellation");
        }
    }

    // Verify the tool detected cancellation via its flag
    assert!(
        was_cancelled.load(std::sync::atomic::Ordering::SeqCst),
        "tool should have detected cancellation via event_stream.cancelled_by_user()"
    );

    // Collect remaining events
    let remaining_events = collect_events_until_stop(&mut events, cx).await;

    // Verify we got a cancellation stop event
    assert_eq!(
        stop_events(remaining_events),
        vec![acp_v2::StopReason::Cancelled],
    );

    // Verify we can send a new message after cancellation
    verify_thread_recovery(&thread, &fake, cx).await;
}

/// Helper to verify thread can recover after cancellation by sending a simple message.
async fn verify_thread_recovery(
    thread: &Entity<Thread>,
    fake: &FakeLanguageModelProvider,
    cx: &mut TestAppContext,
) {
    let events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Testing: reply with 'Hello' then stop."],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();
    let model = thread.read_with(cx, |thread, _| thread.model().cloned().unwrap());
    fake.send_last_text(&model, "Hello");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    let events = events.collect::<Vec<_>>().await;
    thread.update(cx, |thread, _cx| {
        let message = thread.last_received_or_pending_message().unwrap();
        let agent_message = message.as_agent_message().unwrap();
        assert_eq!(
            agent_message.content,
            vec![AgentMessageContent::Text("Hello".to_string())]
        );
    });
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::EndTurn]);
}

/// Waits for a terminal tool to start by watching for a ToolCallUpdate with terminal content.
async fn wait_for_terminal_tool_started(
    events: &mut mpsc::UnboundedReceiver<Result<ThreadEvent>>,
    cx: &mut TestAppContext,
) {
    let deadline = cx.executor().num_cpus() * 100; // Scale with available parallelism
    for _ in 0..deadline {
        cx.run_until_parked();

        while let Some(Some(event)) = events.next().now_or_never() {
            if let Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update))) = &event
            {
                if update.content.value().is_some_and(|content| {
                    content
                        .iter()
                        .any(|c| matches!(c, acp_v2::ToolCallContent::Terminal(_)))
                }) {
                    return;
                }
            }
        }

        cx.background_executor
            .timer(Duration::from_millis(10))
            .await;
    }
    panic!("terminal tool did not start within the expected time");
}

/// Collects events until a Stop event is received, driving the executor to completion.
async fn collect_events_until_stop(
    events: &mut mpsc::UnboundedReceiver<Result<ThreadEvent>>,
    cx: &mut TestAppContext,
) -> Vec<Result<ThreadEvent>> {
    let mut collected = Vec::new();
    let deadline = cx.executor().num_cpus() * 200;

    for _ in 0..deadline {
        cx.executor().advance_clock(Duration::from_millis(10));
        cx.run_until_parked();

        while let Some(Some(event)) = events.next().now_or_never() {
            let is_stop = matches!(&event, Ok(ThreadEvent::Stop(_)));
            collected.push(event);
            if is_stop {
                return collected;
            }
        }
    }
    panic!(
        "did not receive Stop event within the expected time; collected {} events",
        collected.len()
    );
}

#[gpui::test]
async fn test_truncate_while_terminal_tool_running(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    always_allow_tools(cx);
    disable_sandboxing(cx);

    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));
    let handle = environment.terminal_handle.clone().unwrap();

    let message_id = ClientUserMessageId::new();
    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(crate::TerminalTool::new(
                thread.project().clone(),
                environment,
            ));
            thread.send(message_id.clone(), ["run a command"], cx)
        })
        .unwrap();

    cx.run_until_parked();

    // Simulate the model calling the terminal tool
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "terminal_tool_1".into(),
            name: TerminalTool::NAME.into(),
            raw_input: r#"{"command": "sleep 1000", "cd": "."}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"command": "sleep 1000", "cd": "."}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    // Wait for the terminal tool to start running
    wait_for_terminal_tool_started(&mut events, cx).await;

    // Truncate the thread while the terminal is running
    thread
        .update(cx, |thread, cx| thread.truncate(message_id, cx))
        .unwrap();

    // Drive the executor to let cancellation complete
    let _ = collect_events_until_stop(&mut events, cx).await;

    // Verify the terminal was killed
    assert!(
        handle.was_killed(),
        "expected terminal handle to be killed on truncate"
    );

    // Verify the thread is empty after truncation
    thread.update(cx, |thread, _cx| {
        assert_eq!(
            thread.to_markdown(),
            "",
            "expected thread to be empty after truncating the only message"
        );
    });

    // Verify we can send a new message after truncation
    verify_thread_recovery(&thread, &fake, cx).await;
}

#[gpui::test]
async fn test_cancel_multiple_concurrent_terminal_tools(cx: &mut TestAppContext) {
    // Tests that cancellation properly kills all running terminal tools when multiple are active.
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    always_allow_tools(cx);
    disable_sandboxing(cx);

    let environment = Rc::new(MultiTerminalEnvironment::new());

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(crate::TerminalTool::new(
                thread.project().clone(),
                environment.clone(),
            ));
            thread.send(ClientUserMessageId::new(), ["run multiple commands"], cx)
        })
        .unwrap();

    cx.run_until_parked();

    // Simulate the model calling two terminal tools
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "terminal_tool_1".into(),
            name: TerminalTool::NAME.into(),
            raw_input: r#"{"command": "sleep 1000", "cd": "."}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"command": "sleep 1000", "cd": "."}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "terminal_tool_2".into(),
            name: TerminalTool::NAME.into(),
            raw_input: r#"{"command": "sleep 2000", "cd": "."}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"command": "sleep 2000", "cd": "."}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    // Wait for both terminal tools to start by counting terminal content updates
    let mut terminals_started = 0;
    let deadline = cx.executor().num_cpus() * 100;
    for _ in 0..deadline {
        cx.run_until_parked();

        while let Some(Some(event)) = events.next().now_or_never() {
            if let Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update))) = &event
            {
                if update.content.value().is_some_and(|content| {
                    content
                        .iter()
                        .any(|c| matches!(c, acp_v2::ToolCallContent::Terminal(_)))
                }) {
                    terminals_started += 1;
                    if terminals_started >= 2 {
                        break;
                    }
                }
            }
        }
        if terminals_started >= 2 {
            break;
        }

        cx.background_executor
            .timer(Duration::from_millis(10))
            .await;
    }
    assert!(
        terminals_started >= 2,
        "expected 2 terminal tools to start, got {terminals_started}"
    );

    // Cancel the thread while both terminals are running
    thread.update(cx, |thread, cx| thread.cancel(cx)).detach();

    // Collect remaining events
    let remaining_events = collect_events_until_stop(&mut events, cx).await;

    // Verify both terminal handles were killed
    let handles = environment.handles();
    assert_eq!(
        handles.len(),
        2,
        "expected 2 terminal handles to be created"
    );
    assert!(
        handles[0].was_killed(),
        "expected first terminal handle to be killed on cancellation"
    );
    assert!(
        handles[1].was_killed(),
        "expected second terminal handle to be killed on cancellation"
    );

    // Verify we got a cancellation stop event
    assert_eq!(
        stop_events(remaining_events),
        vec![acp_v2::StopReason::Cancelled],
    );
}

#[gpui::test]
async fn test_terminal_tool_stopped_via_terminal_card_button(cx: &mut TestAppContext) {
    // Tests that clicking the stop button on the terminal card (as opposed to the main
    // cancel button) properly reports user stopped via the was_stopped_by_user path.
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    always_allow_tools(cx);
    disable_sandboxing(cx);

    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));
    let handle = environment.terminal_handle.clone().unwrap();

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(crate::TerminalTool::new(
                thread.project().clone(),
                environment,
            ));
            thread.send(ClientUserMessageId::new(), ["run a command"], cx)
        })
        .unwrap();

    cx.run_until_parked();

    // Simulate the model calling the terminal tool
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "terminal_tool_1".into(),
            name: TerminalTool::NAME.into(),
            raw_input: r#"{"command": "sleep 1000", "cd": "."}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"command": "sleep 1000", "cd": "."}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    // Wait for the terminal tool to start running
    wait_for_terminal_tool_started(&mut events, cx).await;

    // Simulate user clicking stop on the terminal card itself.
    // This sets the flag and signals exit (simulating what the real UI would do).
    handle.set_stopped_by_user(true);
    handle.killed.store(true, Ordering::SeqCst);
    handle.signal_exit();

    // Wait for the tool to complete
    cx.run_until_parked();

    // The thread continues after tool completion - simulate the model ending its turn
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    // Collect remaining events
    let remaining_events = collect_events_until_stop(&mut events, cx).await;

    // Verify we got an EndTurn (not Cancelled, since we didn't cancel the thread)
    assert_eq!(
        stop_events(remaining_events),
        vec![acp_v2::StopReason::EndTurn],
    );

    // Verify the tool result indicates user stopped
    thread.update(cx, |thread, _cx| {
        let message = thread.last_received_or_pending_message().unwrap();
        let agent_message = message.as_agent_message().unwrap();

        let tool_use = agent_message
            .content
            .iter()
            .find_map(|content| match content {
                AgentMessageContent::ToolUse(tool_use) => Some(tool_use),
                _ => None,
            })
            .expect("expected tool use in agent message");

        let tool_result = agent_message
            .tool_results
            .get(&tool_use.id)
            .expect("expected tool result");

        let result_text = tool_result.text_contents();

        assert!(
            result_text.contains("The user stopped this command"),
            "expected tool result to indicate user stopped, got: {result_text}"
        );
    });
}

#[gpui::test]
async fn test_terminal_tool_timeout_expires(cx: &mut TestAppContext) {
    // Tests that when a timeout is configured and expires, the tool result indicates timeout.
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;
    always_allow_tools(cx);
    disable_sandboxing(cx);

    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));
    let handle = environment.terminal_handle.clone().unwrap();

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(crate::TerminalTool::new(
                thread.project().clone(),
                environment,
            ));
            thread.send(
                ClientUserMessageId::new(),
                ["run a command with timeout"],
                cx,
            )
        })
        .unwrap();

    cx.run_until_parked();

    // Simulate the model calling the terminal tool with a short timeout
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "terminal_tool_1".into(),
            name: TerminalTool::NAME.into(),
            raw_input: r#"{"command": "sleep 1000", "cd": ".", "timeout_ms": 100}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"command": "sleep 1000", "cd": ".", "timeout_ms": 100}),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    // Wait for the terminal tool to start running
    wait_for_terminal_tool_started(&mut events, cx).await;

    // Advance clock past the timeout
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();

    // The thread continues after tool completion - simulate the model ending its turn
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    // Collect remaining events
    let remaining_events = collect_events_until_stop(&mut events, cx).await;

    // Verify the terminal was killed due to timeout
    assert!(
        handle.was_killed(),
        "expected terminal handle to be killed on timeout"
    );

    // Verify we got an EndTurn (the tool completed, just with timeout)
    assert_eq!(
        stop_events(remaining_events),
        vec![acp_v2::StopReason::EndTurn],
    );

    // Verify the tool result indicates timeout, not user stopped
    thread.update(cx, |thread, _cx| {
        let message = thread.last_received_or_pending_message().unwrap();
        let agent_message = message.as_agent_message().unwrap();

        let tool_use = agent_message
            .content
            .iter()
            .find_map(|content| match content {
                AgentMessageContent::ToolUse(tool_use) => Some(tool_use),
                _ => None,
            })
            .expect("expected tool use in agent message");

        let tool_result = agent_message
            .tool_results
            .get(&tool_use.id)
            .expect("expected tool result");

        let result_text = tool_result.text_contents();

        assert!(
            result_text.contains("timed out"),
            "expected tool result to indicate timeout, got: {result_text}"
        );
        assert!(
            !result_text.contains("The user stopped"),
            "tool result should not mention user stopped when it timed out, got: {result_text}"
        );
    });
}

#[gpui::test]
async fn test_in_progress_send_canceled_by_next_send(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let events_1 = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey 1!");
    cx.run_until_parked();

    let events_2 = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey 2!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    let events_1 = events_1.collect::<Vec<_>>().await;
    assert_eq!(stop_events(events_1), vec![acp_v2::StopReason::Cancelled]);
    let events_2 = events_2.collect::<Vec<_>>().await;
    assert_eq!(stop_events(events_2), vec![acp_v2::StopReason::EndTurn]);
}

#[gpui::test]
async fn test_retry_cancelled_promptly_on_new_send(cx: &mut TestAppContext) {
    // Regression test: when a completion fails with a retryable error (e.g. upstream 500),
    // the retry loop waits on a timer. If the user switches models and sends a new message
    // during that delay, the old turn should exit immediately instead of retrying with the
    // stale model.
    let ThreadTest {
        model: model_a,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Start a turn with model_a.
    let events_1 = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&model_a).len(), 1);

    // Model returns a retryable upstream 500. The turn enters the retry delay.
    fake.send_last_error(
        &model_a,
        LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("test"),
            http_client::StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
            None,
        ),
    );
    fake.end_last(&model_a);
    cx.run_until_parked();

    // The old completion was consumed; model_a has no pending requests yet because the
    // retry timer hasn't fired.
    assert_eq!(fake.pending_completions_for(&model_a).len(), 0);

    // Switch to model_b and send a new message. This cancels the old turn.
    let model_b = fake.update_model("model-b", |model| {
        model.name = LanguageModelName::from("Model B".to_string())
    });
    thread.update(cx, |thread, cx| {
        thread.set_model(model_b.clone(), cx);
    });
    let events_2 = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Continue"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // model_b should have received its completion request.
    assert_eq!(fake.pending_completions_for(&model_b).len(), 1);

    // Advance the clock well past the retry delay (BASE_RETRY_DELAY = 5s).
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();

    // model_a must NOT have received another completion request — the cancelled turn
    // should have exited during the retry delay rather than retrying with the old model.
    assert_eq!(
        fake.pending_completions_for(&model_a).len(),
        0,
        "old model should not receive a retry request after cancellation"
    );

    // Complete model_b's turn.
    let model_b_request = fake.pending_completions_for(&model_b).pop().unwrap();
    fake.send_text(&model_b, &model_b_request, "Done!");
    fake.send_event(
        &model_b,
        &model_b_request,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_stream(&model_b, &model_b_request);

    let events_1 = events_1.collect::<Vec<_>>().await;
    assert_eq!(stop_events(events_1), vec![acp_v2::StopReason::Cancelled]);

    let events_2 = events_2.collect::<Vec<_>>().await;
    assert_eq!(stop_events(events_2), vec![acp_v2::StopReason::EndTurn]);
}

#[gpui::test]
async fn test_subsequent_successful_sends_dont_cancel(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let events_1 = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey 1!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);
    let events_1 = events_1.collect::<Vec<_>>().await;

    let events_2 = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey 2!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);
    let events_2 = events_2.collect::<Vec<_>>().await;

    assert_eq!(stop_events(events_1), vec![acp_v2::StopReason::EndTurn]);
    assert_eq!(stop_events(events_2), vec![acp_v2::StopReason::EndTurn]);
}

#[gpui::test]
async fn test_refusal(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hello
            "}
        );
    });

    fake.send_last_text(&model, "Hey!");
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hello

                ## Assistant

                Hey!
            "}
        );
    });

    // If the model refuses to continue, the thread should remove all the messages after the last user message.
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::Refusal(None)),
    );
    let events = events.collect::<Vec<_>>().await;
    assert_eq!(stop_events(events), vec![acp_v2::StopReason::Refusal]);
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.to_markdown(), "");
    });
}

#[gpui::test]
async fn test_truncate_first_message(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let message_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_id.clone(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hello
            "}
        );
        assert_eq!(thread.latest_token_usage(), None);
    });

    fake.send_last_text(&model, "Hey!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 32_000,
            output_tokens: 16_000,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hello

                ## Assistant

                Hey!
            "}
        );
        assert_eq!(
            thread.latest_token_usage(),
            Some(acp_thread::TokenUsage {
                used_tokens: Some(32_000 + 16_000),
                max_tokens: Some(1_000_000),
                max_output_tokens: None,
                input_tokens: 32_000,
                output_tokens: 16_000,
            })
        );
    });

    thread
        .update(cx, |thread, cx| thread.truncate(message_id, cx))
        .unwrap();
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.to_markdown(), "");
        assert_eq!(thread.latest_token_usage(), None);
    });

    // Ensure we can still send a new message after truncation.
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hi"], cx)
        })
        .unwrap();
    thread.update(cx, |thread, _cx| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hi
            "}
        );
    });
    cx.run_until_parked();
    fake.send_last_text(&model, "Ahoy!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 40_000,
            output_tokens: 20_000,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hi

                ## Assistant

                Ahoy!
            "}
        );

        assert_eq!(
            thread.latest_token_usage(),
            Some(acp_thread::TokenUsage {
                used_tokens: Some(40_000 + 20_000),
                max_tokens: Some(1_000_000),
                max_output_tokens: None,
                input_tokens: 40_000,
                output_tokens: 20_000,
            })
        );
    });
}

#[gpui::test]
async fn test_latest_token_usage_counts_cached_input_tokens(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let message_1_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_1_id, ["Message 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Response 1");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_creation_input_tokens: 25,
            cache_read_input_tokens: 75,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.latest_token_usage(),
            Some(acp_thread::TokenUsage {
                used_tokens: Some(250),
                max_tokens: Some(1_000_000),
                max_output_tokens: None,
                input_tokens: 200,
                output_tokens: 50,
            })
        );
    });

    let message_2_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_2_id.clone(), ["Message 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.tokens_before_message(&message_2_id), Some(200));
    });
}

#[gpui::test]
async fn test_prompt_too_large_marks_token_usage_exceeded(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Message 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Response 1");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..Default::default()
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.latest_token_usage().unwrap().ratio(),
            acp_thread::TokenUsageRatio::Normal
        );
    });

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Message 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_error(
        &model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("test"),
            http_client::StatusCode::PAYLOAD_TOO_LARGE,
            "prompt too large".to_string(),
            None,
        ),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        let usage = thread.latest_token_usage().unwrap();
        assert_eq!(usage.used_tokens, Some(1_000_000));
        assert_eq!(usage.max_tokens, Some(1_000_000));
        assert_eq!(usage.ratio(), acp_thread::TokenUsageRatio::Exceeded);
    });
}

#[gpui::test]
async fn test_prompt_too_large_uses_reported_token_count(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Message 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_error(
        &model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("test"),
            http_client::StatusCode::PAYLOAD_TOO_LARGE,
            "prompt is too long: 1500000 tokens".to_string(),
            None,
        ),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        let usage = thread.latest_token_usage().unwrap();
        assert_eq!(usage.used_tokens, Some(1_500_000));
        assert_eq!(usage.ratio(), acp_thread::TokenUsageRatio::Exceeded);
    });
}

#[gpui::test]
async fn test_cumulative_token_usage(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        project_context,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread
        .update(cx, |thread, cx| {
            thread.add_tool(EchoTool);
            thread.send(ClientUserMessageId::new(), ["Use the echo tool"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // The first request emits two cumulative snapshots; only the final values
    // must be counted, exactly once.
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
            input_tokens: 100,
            output_tokens: 10,
            ..Default::default()
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..Default::default()
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: EchoTool::NAME.into(),
            raw_input: json!({"text": "hello"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "hello"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // The second request (after the tool call) is counted in addition to the first.
    fake.send_last_text(&model, "Done");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
            input_tokens: 200,
            output_tokens: 30,
            ..Default::default()
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let expected = TokenUsage {
        input_tokens: 300,
        output_tokens: 80,
        ..Default::default()
    };
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.cumulative_token_usage(), expected);
    });

    let db_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
    assert_eq!(db_thread.cumulative_token_usage, expected);

    cx.update(|cx| {
        LanguageModelRegistry::test(cx);
    });
    let restored = cx.update(|cx| {
        let thread = thread.read(cx);
        let project = thread.project.clone();
        let context_server_registry = thread.context_server_registry.clone();
        let templates = thread.templates.clone();
        cx.new(|cx| {
            Thread::from_db(
                acp_v2::SessionId::new("restored"),
                db_thread,
                project,
                project_context.clone(),
                context_server_registry,
                templates,
                cx,
            )
        })
    });
    restored.read_with(cx, |thread, _| {
        assert_eq!(thread.cumulative_token_usage(), expected);
    });
}

#[gpui::test]
async fn test_cumulative_token_usage_keeps_accounted_usage_monotonic(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
            input_tokens: 100,
            output_tokens: 10,
            ..Default::default()
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(TokenUsage::default()),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..Default::default()
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.cumulative_token_usage(),
            TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
                ..Default::default()
            }
        );
    });
}

#[gpui::test]
async fn test_truncate_second_message(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Message 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Message 1 response");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 32_000,
            output_tokens: 16_000,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let assert_first_message_state = |cx: &mut TestAppContext| {
        thread.clone().read_with(cx, |thread, _| {
            assert_eq!(
                thread.to_markdown(),
                indoc! {"
                    ## User

                    Message 1

                    ## Assistant

                    Message 1 response
                "}
            );

            assert_eq!(
                thread.latest_token_usage(),
                Some(acp_thread::TokenUsage {
                    used_tokens: Some(32_000 + 16_000),
                    max_tokens: Some(1_000_000),
                    max_output_tokens: None,
                    input_tokens: 32_000,
                    output_tokens: 16_000,
                })
            );
        });
    };

    assert_first_message_state(cx);

    let second_message_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(second_message_id.clone(), ["Message 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Message 2 response");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 40_000,
            output_tokens: 20_000,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Message 1

                ## Assistant

                Message 1 response

                ## User

                Message 2

                ## Assistant

                Message 2 response
            "}
        );

        assert_eq!(
            thread.latest_token_usage(),
            Some(acp_thread::TokenUsage {
                used_tokens: Some(40_000 + 20_000),
                max_tokens: Some(1_000_000),
                max_output_tokens: None,
                input_tokens: 40_000,
                output_tokens: 20_000,
            })
        );
    });

    thread
        .update(cx, |thread, cx| thread.truncate(second_message_id, cx))
        .unwrap();
    cx.run_until_parked();

    assert_first_message_state(cx);
}

#[gpui::test]
async fn test_title_generation(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let summary_model = fake.model("summary");
    thread.update(cx, |thread, cx| {
        thread.set_summarization_model(Some(summary_model.clone()), cx)
    });

    let send = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Hey!");
    fake.end_last(&model);
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| assert_eq!(thread.title(), None));

    // Ensure the summary model has been invoked to generate a title.
    let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
    fake.send_text(&summary_model, &summary_request, "Hello ");
    fake.send_text(&summary_model, &summary_request, "world\nG");
    fake.send_text(&summary_model, &summary_request, "oodnight Moon");
    fake.end_stream(&summary_model, &summary_request);
    send.collect::<Vec<_>>().await;
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.title(), Some("Hello world".into()))
    });

    // Send another message, ensuring no title is generated this time.
    let send = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello again"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey again!");
    fake.end_last(&model);
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&summary_model), Vec::new());
    send.collect::<Vec<_>>().await;
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.title(), Some("Hello world".into()))
    });
}

#[gpui::test]
async fn test_title_generation_disabled_by_settings(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let set_auto_generate_thread_titles = |enabled, cx: &mut TestAppContext| {
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.auto_generate_thread_titles = enabled;
            agent_settings::AgentSettings::override_global(settings, cx);
        })
    };
    set_auto_generate_thread_titles(false, cx);

    let summary_model = fake.model("summary");
    thread.update(cx, |thread, cx| {
        thread.set_summarization_model(Some(summary_model.clone()), cx)
    });

    let send = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Hey!");
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| assert_eq!(thread.title(), None));
    assert_eq!(fake.pending_completions_for(&summary_model), Vec::new());
    send.collect::<Vec<_>>().await;
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| assert_eq!(thread.title(), None));

    set_auto_generate_thread_titles(true, cx);
    let send = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello again"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey again!");
    fake.end_last(&model);
    cx.run_until_parked();
    let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
    fake.send_text(&summary_model, &summary_request, "Auto title\n");
    fake.end_stream(&summary_model, &summary_request);
    send.collect::<Vec<_>>().await;
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.title(), Some("Auto title".into()))
    });

    set_auto_generate_thread_titles(false, cx);
    thread.update(cx, |thread, cx| {
        assert!(thread.regenerate_title(cx));
    });
    cx.run_until_parked();
    let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
    fake.send_text(&summary_model, &summary_request, "Manual title\n");
    fake.end_stream(&summary_model, &summary_request);
    cx.run_until_parked();
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.title(), Some("Manual title".into()))
    });
}

#[gpui::test]
async fn test_stream_thread_title_keeps_only_first_line(cx: &mut TestAppContext) {
    let request = LanguageModelRequest::default();
    let fake = cx.update(LanguageModelRegistry::test);
    let registered_model = fake.model("fake");

    let title_task = cx.spawn({
        let registered_model = registered_model.clone();
        async move |cx| crate::stream_thread_title(registered_model, request, &cx).await
    });

    cx.run_until_parked();

    fake.send_last_text(&registered_model, "Hello world\nGoodnight Moon");
    fake.end_last(&registered_model);

    let title = title_task.await.unwrap();
    assert_eq!(title, "Hello world");
}

#[gpui::test]
async fn test_stream_thread_title_stops_when_newline_ends_chunk(cx: &mut TestAppContext) {
    let request = LanguageModelRequest::default();
    let fake = cx.update(LanguageModelRegistry::test);
    let registered_model = fake.model("fake");

    let title_task = cx.spawn({
        let registered_model = registered_model.clone();
        async move |cx| crate::stream_thread_title(registered_model, request, &cx).await
    });

    cx.run_until_parked();

    fake.send_last_text(&registered_model, "Hello world\n");
    fake.send_last_text(&registered_model, "Goodnight Moon");
    fake.end_last(&registered_model);

    let title = title_task.await.unwrap();
    assert_eq!(title, "Hello world");
}

// `Thread::to_markdown` (live native) and `DbThread::to_markdown` (persisted
// native) must stay byte-for-byte identical for the same messages, since both
// back the sidebar's native "Open Thread as Markdown" action. This pins that
// they share a single rendering path.
#[gpui::test]
async fn test_db_thread_markdown_matches_live_thread(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let send = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Hey there!");
    fake.end_last(&model);
    send.collect::<Vec<_>>().await;
    cx.run_until_parked();

    let db_thread = thread.update(cx, |thread, cx| thread.to_db(cx)).await;
    let live_markdown = thread.read_with(cx, |thread, _| thread.to_markdown());

    assert!(!live_markdown.is_empty());
    assert_eq!(db_thread.to_markdown(), live_markdown);
}

#[gpui::test]
async fn test_title_generation_failure_allows_retry(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let summary_model = fake.model("summary");
    thread.update(cx, |thread, cx| {
        thread.set_summarization_model(Some(summary_model.clone()), cx)
    });

    let send = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Hey!");
    fake.end_last(&model);
    cx.run_until_parked();

    let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
    fake.send_error(
        &summary_model,
        &summary_request,
        LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("test"),
            gpui::http_client::StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
            None,
        ),
    );
    fake.end_stream(&summary_model, &summary_request);
    send.collect::<Vec<_>>().await;
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.title(), None);
        assert!(thread.has_failed_title_generation());
        assert!(
            thread
                .title_generation_error()
                .is_some_and(|error| error.contains("Internal server error"))
        );
        assert!(!thread.is_generating_title());
    });

    thread.update(cx, |thread, cx| {
        thread.generate_title(cx);
    });
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert!(!thread.has_failed_title_generation());
        assert_eq!(thread.title_generation_error(), None);
        assert!(thread.is_generating_title());
    });

    let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
    fake.send_text(&summary_model, &summary_request, "Retried title");
    fake.end_stream(&summary_model, &summary_request);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.title(), Some("Retried title".into()));
        assert!(!thread.has_failed_title_generation());
        assert_eq!(thread.title_generation_error(), None);
        assert!(!thread.is_generating_title());
    });
}

#[gpui::test]
async fn test_building_request_with_pending_tools(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let _events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.add_tool(EchoTool);
            thread.send(ClientUserMessageId::new(), ["Hey!"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let permission_tool_use = LanguageModelToolUse {
        id: "tool_id_1".into(),
        name: ToolRequiringPermission::NAME.into(),
        raw_input: "{}".into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({})),
        is_input_complete: true,
        thought_signature: None,
    };
    let echo_tool_use = LanguageModelToolUse {
        id: "tool_id_2".into(),
        name: EchoTool::NAME.into(),
        raw_input: json!({"text": "test"}).to_string(),
        input: language_model::LanguageModelToolUseInput::Json(json!({"text": "test"})),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_last_text(&model, "Hi!");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(permission_tool_use),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(echo_tool_use.clone()),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Ensure pending tools are skipped when building a request.
    let request = thread
        .read_with(cx, |thread, cx| {
            thread.build_completion_request(CompletionIntent::ToolResults, cx)
        })
        .unwrap();
    assert_eq!(
        request.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Hey!".into()],
                cache: true,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![
                    MessageContent::Text("Hi!".into()),
                    MessageContent::ToolUse(echo_tool_use.clone())
                ],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::ToolResult(LanguageModelToolResult {
                    tool_use_id: echo_tool_use.id.clone(),
                    tool_name: echo_tool_use.name,
                    is_error: false,
                    content: vec!["test".into()],
                    output: Some("test".into()),
                    loaded_tools: Vec::new(),
                })],
                cache: false,
                reasoning_details: None,
            },
        ],
    );
}

#[gpui::test]
async fn test_agent_connection(cx: &mut TestAppContext) {
    cx.update(settings::init);
    let templates = Templates::new();
    let fake_fs = fs::FakeFs::new(cx.background_executor.clone());

    // Initialize language model system with test provider
    cx.update(|cx| {
        <dyn fs::Fs>::set_global(fake_fs.clone(), cx);
        gpui_tokio::init(cx);

        let http_client = FakeHttpClient::with_404_response();
        let clock = Arc::new(clock::FakeSystemClock::new());
        let client = Client::new(clock, http_client, cx);
        let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
        language_model::init(cx);
        RefreshLlmTokenListener::register(client.clone(), user_store.clone(), cx);
        language_models::init(user_store, client.clone(), cx);
    });
    let fake = cx.update(LanguageModelRegistry::test);
    cx.executor().forbid_parking();

    // Create a project for new_thread
    fake_fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fake_fs.clone(), [Path::new("/test")], cx).await;
    let cwd = PathList::new(&[Path::new("/test")]);
    let thread_store = cx.new(|cx| ThreadStore::new(cx));

    // Create agent and connection
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store, templates.clone(), fake_fs.clone(), cx));
    let connection = NativeAgentConnection(agent.clone());

    // Create a thread using new_thread
    let connection_rc = Rc::new(connection.clone());
    let acp_thread = cx
        .update(|cx| connection_rc.new_session(project, cwd, cx))
        .await
        .expect("new_thread should succeed");

    // Get the session_id from the AcpThread
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());

    // Test model_selector returns Some
    let selector_opt = connection.model_selector(&session_id);
    assert!(
        selector_opt.is_some(),
        "agent should always support ModelSelector"
    );
    let selector = selector_opt.unwrap();

    // Test list_models
    let listed_models = cx
        .update(|cx| selector.list_models(cx))
        .await
        .expect("list_models should succeed");
    let AgentModelList::Grouped(listed_models) = listed_models else {
        panic!("Unexpected model list type");
    };
    assert!(!listed_models.is_empty(), "should have at least one model");
    assert_eq!(
        listed_models[&AgentModelGroupName("Fake".into())][0]
            .id
            .as_ref(),
        "fake/fake"
    );

    // Test selected_model returns the default
    let model = cx
        .update(|cx| selector.selected_model(cx))
        .await
        .expect("selected_model should succeed");
    let model = cx
        .update(|cx| agent.read(cx).models().model_from_id(&model.id))
        .unwrap();
    assert_eq!(model.id().0, "fake", "should return default model");

    let request = acp_thread.update(cx, |thread, cx| thread.send(vec!["abc".into()], cx));
    cx.run_until_parked();
    fake.send_last_text(&model, "def");
    cx.run_until_parked();
    acp_thread.read_with(cx, |thread, cx| {
        assert_eq!(
            thread.to_markdown(cx),
            indoc! {"
                ## User

                abc

                ## Assistant

                def

            "}
        )
    });

    // Test cancel
    cx.update(|cx| connection.cancel(&session_id, cx))
        .expect("cancellation succeeds");
    request.await.expect("prompt should fail gracefully");

    // Explicitly close the session and drop the ACP thread.
    drop(acp_thread);
    release_dropped_entities(cx);
    let result = cx
        .update(|cx| {
            connection
                .submit_native(session_id.clone(), Some(vec!["ghi".into()]), cx)
                .0
        })
        .await;
    assert_eq!(
        result.as_ref().unwrap_err().to_string(),
        "Session not found",
        "unexpected result: {:?}",
        result
    );
}

#[gpui::test]
async fn test_tool_updates_to_completion(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        thread,
        fake,
        ..
    } = setup(cx, TestModel::Fake).await;
    thread.update(cx, |thread, _cx| thread.add_tool(EchoTool));

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Echo something"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Simulate streaming partial input.
    let input = json!({});
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "1".into(),
            name: EchoTool::NAME.into(),
            raw_input: input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(input),
            is_input_complete: false,
            thought_signature: None,
        }),
    );

    // Input streaming completed
    let input = json!({ "text": "Hello!" });
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "1".into(),
            name: "echo".into(),
            raw_input: input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // User message is index 0, so the tool call is scoped to index 1 (see
    // `scoped_tool_call_id`).
    let tool_call_id = scoped_tool_call_id(1, &"1".into());

    let tool_call = expect_tool_call(&mut events).await;
    assert_eq!(
        tool_call,
        acp_v2::ToolCallUpdate::new(tool_call_id.clone())
            .title("Echo")
            .name("echo")
            .kind(acp_v2::ToolKind::Other)
            .status(acp_v2::ToolCallStatus::Pending)
            .raw_input(json!({}))
    );
    let update = expect_tool_call_update_fields(&mut events).await;
    assert_eq!(
        update,
        acp_v2::ToolCallUpdate::new(tool_call_id.clone())
            .title("Echo")
            .kind(acp_v2::ToolKind::Other)
            .raw_input(json!({ "text": "Hello!"}))
    );
    let update = expect_tool_call_update_fields(&mut events).await;
    assert_eq!(
        update,
        acp_v2::ToolCallUpdate::new(tool_call_id.clone())
            .status(acp_v2::ToolCallStatus::InProgress)
    );
    let update = expect_tool_call_update_fields(&mut events).await;
    assert_eq!(
        update,
        acp_v2::ToolCallUpdate::new(tool_call_id)
            .status(acp_v2::ToolCallStatus::Completed)
            .raw_output("Hello!")
    );
}

#[gpui::test]
async fn test_send_no_retry_on_success(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        thread,
        fake,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello!"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Hey!");
    fake.end_last(&model);

    let mut retry_events = Vec::new();
    while let Some(Ok(event)) = events.next().await {
        match event {
            ThreadEvent::Retry(retry_status) => {
                retry_events.push(retry_status);
            }
            ThreadEvent::Stop(..) => break,
            _ => {}
        }
    }

    assert_eq!(retry_events.len(), 0);
    thread.read_with(cx, |thread, _cx| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hello!

                ## Assistant

                Hey!
            "}
        )
    });
}

#[gpui::test]
async fn test_send_retry_on_error(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        thread,
        fake,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello!"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_text(&model, "Hey,");
    fake.send_last_error(
        &model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("Anthropic"),
            http_client::StatusCode::SERVICE_UNAVAILABLE,
            "Anthropic's API servers are overloaded right now".to_string(),
            Some(Duration::from_secs(3)),
        ),
    );
    fake.end_last(&model);

    cx.executor()
        .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
            3,
        )));
    cx.run_until_parked();

    fake.send_last_text(&model, "there!");
    fake.end_last(&model);
    cx.run_until_parked();

    let mut retry_events = Vec::new();
    while let Some(Ok(event)) = events.next().await {
        match event {
            ThreadEvent::Retry(retry_status) => {
                retry_events.push(retry_status);
            }
            ThreadEvent::Stop(..) => break,
            _ => {}
        }
    }

    assert_eq!(retry_events.len(), 1);
    assert!(matches!(
        retry_events[0],
        acp_thread::RetryStatus { attempt: 1, .. }
    ));
    thread.read_with(cx, |thread, _cx| {
        assert_eq!(
            thread.to_markdown(),
            indoc! {"
                ## User

                Hello!

                ## Assistant

                Hey,

                [resume]

                ## Assistant

                there!
            "}
        )
    });
}

#[gpui::test]
async fn test_send_retry_finishes_tool_calls_on_error(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        thread,
        fake,
        ..
    } = setup(cx, TestModel::Fake).await;

    let events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(EchoTool);
            thread.send(ClientUserMessageId::new(), ["Call the echo tool!"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let tool_use_1 = LanguageModelToolUse {
        id: "tool_1".into(),
        name: EchoTool::NAME.into(),
        raw_input: json!({"text": "test"}).to_string(),
        input: language_model::LanguageModelToolUseInput::Json(json!({"text": "test"})),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(tool_use_1.clone()),
    );
    fake.send_last_error(
        &model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("Anthropic"),
            http_client::StatusCode::SERVICE_UNAVAILABLE,
            "Anthropic's API servers are overloaded right now".to_string(),
            Some(Duration::from_secs(3)),
        ),
    );
    fake.end_last(&model);

    cx.executor()
        .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
            3,
        )));
    let completion = fake.pending_completions().pop().unwrap();
    assert_eq!(
        completion.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Call the echo tool!".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![language_model::MessageContent::ToolUse(tool_use_1.clone())],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![language_model::MessageContent::ToolResult(
                    LanguageModelToolResult {
                        tool_use_id: tool_use_1.id.clone(),
                        tool_name: tool_use_1.name.clone(),
                        is_error: false,
                        content: vec!["test".into()],
                        output: Some("test".into()),
                        loaded_tools: Vec::new(),
                    }
                )],
                cache: true,
                reasoning_details: None,
            },
        ]
    );

    fake.send_last_text(&model, "Done");
    fake.end_last(&model);
    cx.run_until_parked();
    events.collect::<Vec<_>>().await;
    thread.read_with(cx, |thread, _cx| {
        assert_eq!(
            thread.last_received_or_pending_message().as_deref(),
            Some(&Message::Agent(AgentMessage {
                content: vec![AgentMessageContent::Text("Done".into())],
                tool_results: IndexMap::default(),
                reasoning_details: None,
            }))
        );
    })
}

#[gpui::test]
async fn test_send_max_retries_exceeded(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        thread,
        fake,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Hello!"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    for _ in 0..crate::thread::MAX_RETRY_ATTEMPTS + 1 {
        fake.send_last_error(
            &model,
            LanguageModelCompletionError::from_http_status(
                LanguageModelProviderName::new("Anthropic"),
                http_client::StatusCode::SERVICE_UNAVAILABLE,
                "Anthropic's API servers are overloaded right now".to_string(),
                Some(Duration::from_secs(3)),
            ),
        );
        fake.end_last(&model);
        cx.executor()
            .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
                3,
            )));
        cx.run_until_parked();
    }

    let mut errors = Vec::new();
    let mut retry_events = Vec::new();
    while let Some(event) = events.next().await {
        match event {
            Ok(ThreadEvent::Retry(retry_status)) => {
                retry_events.push(retry_status);
            }
            Ok(ThreadEvent::Stop(..)) => break,
            Err(error) => errors.push(error),
            _ => {}
        }
    }

    assert_eq!(
        retry_events.len(),
        crate::thread::MAX_RETRY_ATTEMPTS as usize
    );
    for i in 0..crate::thread::MAX_RETRY_ATTEMPTS as usize {
        assert_eq!(retry_events[i].attempt, i + 1);
    }
    assert_eq!(errors.len(), 1);
    let error = errors[0]
        .downcast_ref::<LanguageModelCompletionError>()
        .unwrap();
    assert!(matches!(
        error,
        LanguageModelCompletionError::ProviderRejection {
            category: ProviderErrorCategory::Overloaded,
            ..
        }
    ));
}

#[gpui::test]
async fn test_streaming_tool_completes_when_llm_stream_ends_without_final_input(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    always_allow_tools(cx);

    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(StreamingEchoTool::new());
    });

    let _events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Use the streaming_echo tool"],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    // Send a partial tool use (is_input_complete = false), simulating the LLM
    // streaming input for a tool.
    let tool_use = LanguageModelToolUse {
        id: "tool_1".into(),
        name: "streaming_echo".into(),
        raw_input: r#"{"text": "partial"}"#.into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({"text": "partial"})),
        is_input_complete: false,
        thought_signature: None,
    };
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(tool_use.clone()),
    );
    cx.run_until_parked();

    // Send a stream error WITHOUT ever sending is_input_complete = true.
    // Before the fix, this would deadlock: the tool waits for more partials
    // (or cancellation), run_turn_internal waits for the tool, and the sender
    // keeping the channel open lives inside RunningTurn.
    fake.send_last_error(
        &model,
        LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("test"),
            http_client::StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
            None,
        ),
    );
    fake.end_last(&model);

    // Advance past the retry delay so run_turn_internal retries.
    cx.executor()
        .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
            5,
        )));
    cx.run_until_parked();

    // The retry request should contain the streaming tool's error result,
    // proving the tool terminated and its result was forwarded.
    let completion = fake.pending_completions().pop().expect("No running turn");
    assert_eq!(
        completion.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Use the streaming_echo tool".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![language_model::MessageContent::ToolUse(tool_use.clone())],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![language_model::MessageContent::ToolResult(
                    LanguageModelToolResult {
                        tool_use_id: tool_use.id.clone(),
                        tool_name: tool_use.name,
                        is_error: true,
                        content: vec!["tool input was not fully received".into(),],
                        output: Some("tool input was not fully received".into()),
                        loaded_tools: Vec::new(),
                    }
                )],
                cache: true,
                reasoning_details: None,
            },
        ]
    );

    // Finish the retry round so the turn completes cleanly.
    fake.send_last_text(&model, "Done");
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _cx| {
        assert!(
            thread.is_turn_complete(),
            "Thread should not be stuck; the turn should have completed",
        );
    });
}

#[gpui::test]
async fn test_streaming_tool_json_parse_error_is_forwarded_to_running_tool(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    always_allow_tools(cx);

    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(StreamingJsonErrorContextTool);
    });

    let _events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Use the streaming_json_error_context tool"],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    let tool_use = LanguageModelToolUse {
        id: "tool_1".into(),
        name: StreamingJsonErrorContextTool::NAME.into(),
        raw_input: r#"{"text": "partial"#.into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({"text": "partial"})),
        is_input_complete: false,
        thought_signature: None,
    };
    fake.send_last_event(&model, LanguageModelCompletionEvent::ToolUse(tool_use));
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUseJsonParseError {
            id: "tool_1".into(),
            tool_name: StreamingJsonErrorContextTool::NAME.into(),
            raw_input: r#"{"text": "partial"#.into(),
            json_parse_error: "EOF while parsing a string at line 1 column 17".into(),
        },
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::ToolUse),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    cx.executor().advance_clock(Duration::from_secs(5));
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().expect("No running turn");

    let tool_results: Vec<_> = completion
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            MessageContent::ToolResult(result)
                if result.tool_use_id == language_model::LanguageModelToolUseId::from("tool_1") =>
            {
                Some(result)
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        tool_results.len(),
        1,
        "Expected exactly 1 tool result for tool_1, got {}: {:#?}",
        tool_results.len(),
        tool_results
    );

    let result = tool_results[0];
    assert!(result.is_error);
    let content_text = result.text_contents();
    assert!(
        content_text.contains("Saw partial text 'partial' before invalid JSON"),
        "Expected tool-enriched partial context, got: {content_text}"
    );
    assert!(
        content_text
            .contains("Error parsing input JSON: EOF while parsing a string at line 1 column 17"),
        "Expected forwarded JSON parse error, got: {content_text}"
    );
    assert!(
        !content_text.contains("tool input was not fully received"),
        "Should not contain orphaned sender error, got: {content_text}"
    );

    fake.send_last_text(&model, "Done");
    fake.end_last(&model);
    cx.run_until_parked();

    thread.read_with(cx, |thread, _cx| {
        assert!(
            thread.is_turn_complete(),
            "Thread should not be stuck; the turn should have completed",
        );
    });
}

/// Filters out the stop events for asserting against in tests
fn stop_events(result_events: Vec<Result<ThreadEvent>>) -> Vec<acp_v2::StopReason> {
    result_events
        .into_iter()
        .filter_map(|event| match event.unwrap() {
            ThreadEvent::Stop(stop_reason) => Some(stop_reason),
            _ => None,
        })
        .collect()
}

struct ThreadTest {
    model: LanguageModel,
    /// Serves `model`; unused with `TestModel::Sonnet4`.
    fake: Arc<FakeLanguageModelProvider>,
    thread: Entity<Thread>,
    project_context: Entity<ProjectContext>,
    context_server_store: Entity<ContextServerStore>,
    fs: Arc<FakeFs>,
}

enum TestModel {
    Sonnet4,
    Fake,
}

impl TestModel {
    fn id(&self) -> LanguageModelId {
        match self {
            TestModel::Sonnet4 => LanguageModelId("claude-sonnet-4-latest".into()),
            TestModel::Fake => unreachable!(),
        }
    }
}

async fn setup(cx: &mut TestAppContext, model: TestModel) -> ThreadTest {
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.create_dir(paths::settings_file().parent().unwrap())
        .await
        .unwrap();
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "default_profile": "test-profile",
                "profiles": {
                    "test-profile": {
                        "name": "Test Profile",
                        "tools": {
                            EchoTool::NAME: true,
                            DelayTool::NAME: true,
                            WordListTool::NAME: true,
                            ToolRequiringPermission::NAME: true,
                            ToolRequiringPermission2::NAME: true,
                            InfiniteTool::NAME: true,
                            CancellationAwareTool::NAME: true,
                            StreamingEchoTool::NAME: true,
                            StreamingJsonErrorContextTool::NAME: true,
                            StreamingFailingEchoTool::NAME: true,
                            TerminalTool::NAME: true,
                        }
                    }
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;

    let fake = cx.update(|cx| {
        settings::init(cx);

        let fake = match model {
            TestModel::Fake => LanguageModelRegistry::test(cx),
            TestModel::Sonnet4 => {
                <dyn fs::Fs>::set_global(fs.clone(), cx);
                gpui_tokio::init(cx);
                let http_client = ReqwestClient::user_agent("agent tests").unwrap();
                cx.set_http_client(Arc::new(http_client));
                let client = Client::production(cx);
                let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
                language_model::init(cx);
                RefreshLlmTokenListener::register(client.clone(), user_store.clone(), cx);
                language_models::init(user_store, client.clone(), cx);
                Arc::new(FakeLanguageModelProvider::default())
            }
        };

        watch_settings(fs.clone(), cx);
        fake
    });

    let templates = Templates::new();

    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;

    let model = cx
        .update(|cx| {
            if let TestModel::Fake = model {
                Task::ready(fake.model("fake"))
            } else {
                let model_id = model.id();
                let models = LanguageModelRegistry::read_global(cx);
                let model = models
                    .available_models(cx)
                    .find(|model| model.id() == model_id)
                    .unwrap();

                let provider = models.provider(&model.provider_id()).unwrap();
                let authenticated = provider.authenticate(cx);

                cx.spawn(async move |_cx| {
                    authenticated.await.unwrap();
                    model
                })
            }
        })
        .await;

    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    // Thread::new snapshots the default profile, so load the watched settings first.
    cx.run_until_parked();
    let thread = cx.new(|cx| {
        Thread::new(
            project,
            project_context.clone(),
            context_server_registry,
            templates,
            Some(model.clone()),
            cx,
        )
    });
    ThreadTest {
        model,
        fake,
        thread,
        project_context,
        context_server_store,
        fs,
    }
}

#[cfg(test)]
#[ctor::ctor(unsafe)]
fn init_logger() {
    if std::env::var("RUST_LOG").is_ok() {
        env_logger::init();
    }
}

fn watch_settings(fs: Arc<dyn Fs>, cx: &mut App) {
    let fs = fs.clone();
    cx.spawn({
        async move |cx| {
            let (mut new_settings_content_rx, watcher_task) = settings::watch_config_file(
                cx.background_executor(),
                fs,
                paths::settings_file().clone(),
            );
            let _watcher_task = watcher_task;

            while let Some(new_settings_content) = new_settings_content_rx.next().await {
                cx.update(|cx| {
                    SettingsStore::update_global(cx, |settings, cx| {
                        settings.set_user_settings(&new_settings_content, cx)
                    })
                })
                .ok();
            }
        }
    })
    .detach();
}

fn tool_names_for_completion(completion: &LanguageModelRequest) -> Vec<String> {
    completion
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

fn setup_context_server(
    name: &'static str,
    tools: Vec<context_server::types::Tool>,
    context_server_store: &Entity<ContextServerStore>,
    cx: &mut TestAppContext,
) -> mpsc::UnboundedReceiver<(
    context_server::types::CallToolParams,
    oneshot::Sender<context_server::types::CallToolResponse>,
)> {
    cx.update(|cx| {
        let mut settings = ProjectSettings::get_global(cx).clone();
        settings.context_servers.insert(
            name.into(),
            project::project_settings::ContextServerSettings::Stdio {
                enabled: true,
                remote: false,
                command: ContextServerCommand {
                    path: "somebinary".into(),
                    args: Vec::new(),
                    env: None,
                    timeout: None,
                },
            },
        );
        ProjectSettings::override_global(settings, cx);
    });

    let (mcp_tool_calls_tx, mcp_tool_calls_rx) = mpsc::unbounded();
    let fake_transport = context_server::test::create_fake_transport(name, cx.executor())
        .on_request::<context_server::types::requests::Initialize, _>(move |_params| async move {
            context_server::types::InitializeResponse {
                protocol_version: context_server::types::ProtocolVersion(
                    context_server::types::LATEST_PROTOCOL_VERSION.to_string(),
                ),
                server_info: context_server::types::Implementation {
                    name: name.into(),
                    title: None,
                    version: "1.0.0".to_string(),
                    description: None,
                },
                capabilities: context_server::types::ServerCapabilities {
                    tools: Some(context_server::types::ToolsCapabilities {
                        list_changed: Some(true),
                    }),
                    ..Default::default()
                },
                meta: None,
            }
        })
        .on_request::<context_server::types::requests::ListTools, _>(move |_params| {
            let tools = tools.clone();
            async move {
                context_server::types::ListToolsResponse {
                    tools,
                    next_cursor: None,
                    meta: None,
                }
            }
        })
        .on_request::<context_server::types::requests::CallTool, _>(move |params| {
            let mcp_tool_calls_tx = mcp_tool_calls_tx.clone();
            async move {
                let (response_tx, response_rx) = oneshot::channel();
                mcp_tool_calls_tx
                    .unbounded_send((params, response_tx))
                    .unwrap();
                response_rx.await.unwrap()
            }
        });
    context_server_store.update(cx, |store, cx| {
        store.start_server(
            Arc::new(ContextServer::new(
                ContextServerId(name.into()),
                Arc::new(fake_transport),
            )),
            cx,
        );
    });
    cx.run_until_parked();
    mcp_tool_calls_rx
}

#[gpui::test]
async fn test_tokens_before_message(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    // First message
    let message_1_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_1_id.clone(), ["First message"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Before any response, tokens_before_message should return None for first message
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.tokens_before_message(&message_1_id),
            None,
            "First message should have no tokens before it"
        );
    });

    // Complete first message with usage
    fake.send_last_text(&model, "Response 1");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // First message still has no tokens before it
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.tokens_before_message(&message_1_id),
            None,
            "First message should still have no tokens before it after response"
        );
    });

    // Second message
    let message_2_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_2_id.clone(), ["Second message"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Second message should have first message's input tokens before it
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.tokens_before_message(&message_2_id),
            Some(100),
            "Second message should have 100 tokens before it (from first request)"
        );
    });

    // Complete second message
    fake.send_last_text(&model, "Response 2");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 250, // Total for this request (includes previous context)
            output_tokens: 75,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Third message
    let message_3_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_3_id.clone(), ["Third message"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Third message should have second message's input tokens (250) before it
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.tokens_before_message(&message_3_id),
            Some(250),
            "Third message should have 250 tokens before it (from second request)"
        );
        // Second message should still have 100
        assert_eq!(
            thread.tokens_before_message(&message_2_id),
            Some(100),
            "Second message should still have 100 tokens before it"
        );
        // First message still has none
        assert_eq!(
            thread.tokens_before_message(&message_1_id),
            None,
            "First message should still have no tokens before it"
        );
    });
}

#[gpui::test]
async fn test_tokens_before_message_after_truncate(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Set up three messages with responses
    let message_1_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_1_id.clone(), ["Message 1"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Response 1");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let message_2_id = ClientUserMessageId::new();
    thread
        .update(cx, |thread, cx| {
            thread.send(message_2_id.clone(), ["Message 2"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    fake.send_last_text(&model, "Response 2");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
            input_tokens: 250,
            output_tokens: 75,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Verify initial state
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.tokens_before_message(&message_2_id), Some(100));
    });

    // Truncate at message 2 (removes message 2 and everything after)
    thread
        .update(cx, |thread, cx| thread.truncate(message_2_id.clone(), cx))
        .unwrap();
    cx.run_until_parked();

    // After truncation, message_2_id no longer exists, so lookup should return None
    thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.tokens_before_message(&message_2_id),
            None,
            "After truncation, message 2 no longer exists"
        );
        // Message 1 still exists but has no tokens before it
        assert_eq!(
            thread.tokens_before_message(&message_1_id),
            None,
            "First message still has no tokens before it"
        );
    });
}

#[gpui::test]
async fn test_terminal_tool_permission_rules(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root", json!({})).await;
    let project = Project::test(fs, ["/root".as_ref()], cx).await;

    // Test 1: Deny rule blocks command
    {
        let environment = Rc::new(cx.update(|cx| {
            FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
        }));

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                TerminalTool::NAME.into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Confirm),
                    always_allow: vec![],
                    always_deny: vec![
                        agent_settings::CompiledRegex::new(r"rm\s+-rf", false).unwrap(),
                    ],
                    always_confirm: vec![],
                    invalid_patterns: vec![],
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(crate::TerminalTool::new(project.clone(), environment));
        let (event_stream, _rx) = crate::ToolCallEventStream::test();

        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(crate::TerminalToolInput {
                    command: "rm -rf /".to_string(),
                    cd: ".".to_string(),
                    timeout_ms: None,
                    ..Default::default()
                }),
                event_stream,
                cx,
            )
        });

        let result = task.await;
        assert!(
            result.is_err(),
            "expected command to be blocked by deny rule"
        );
        let err_msg = result.unwrap_err().to_lowercase();
        assert!(
            err_msg.contains("blocked"),
            "error should mention the command was blocked"
        );
    }

    // Test 2: Allow rule skips confirmation (and overrides default: Deny)
    {
        let environment = Rc::new(cx.update(|cx| {
            FakeThreadEnvironment::default()
                .with_terminal(FakeTerminalHandle::new_with_immediate_exit(cx, 0))
        }));

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                TerminalTool::NAME.into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Deny),
                    always_allow: vec![
                        agent_settings::CompiledRegex::new(r"^echo\s", false).unwrap(),
                    ],
                    always_deny: vec![],
                    always_confirm: vec![],
                    invalid_patterns: vec![],
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(crate::TerminalTool::new(project.clone(), environment));
        let (event_stream, mut rx) = crate::ToolCallEventStream::test();

        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(crate::TerminalToolInput {
                    command: "echo hello".to_string(),
                    cd: ".".to_string(),
                    timeout_ms: None,
                    ..Default::default()
                }),
                event_stream,
                cx,
            )
        });

        let update = rx.expect_update_fields().await;
        assert!(
            update.content.value().iter().any(|blocks| {
                blocks
                    .iter()
                    .any(|c| matches!(c, acp_v2::ToolCallContent::Terminal(_)))
            }),
            "expected terminal content (allow rule should skip confirmation and override default deny)"
        );

        let result = task.await;
        assert!(
            result.is_ok(),
            "expected command to succeed without confirmation"
        );
    }

    // Test 3: global default: allow does NOT override always_confirm patterns
    {
        let environment = Rc::new(cx.update(|cx| {
            FakeThreadEnvironment::default()
                .with_terminal(FakeTerminalHandle::new_with_immediate_exit(cx, 0))
        }));

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            settings.tool_permissions.tools.insert(
                TerminalTool::NAME.into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Allow),
                    always_allow: vec![],
                    always_deny: vec![],
                    always_confirm: vec![
                        agent_settings::CompiledRegex::new(r"sudo", false).unwrap(),
                    ],
                    invalid_patterns: vec![],
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(crate::TerminalTool::new(project.clone(), environment));
        let (event_stream, mut rx) = crate::ToolCallEventStream::test();

        let _task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(crate::TerminalToolInput {
                    command: "sudo rm file".to_string(),
                    cd: ".".to_string(),
                    timeout_ms: None,
                    ..Default::default()
                }),
                event_stream,
                cx,
            )
        });

        // With global default: allow, confirm patterns are still respected
        // The expect_authorization() call will panic if no authorization is requested,
        // which validates that the confirm pattern still triggers confirmation
        let _auth = rx.expect_authorization().await;

        drop(_task);
    }

    // Test 4: tool-specific default: deny is respected even with global default: allow
    {
        let environment = Rc::new(cx.update(|cx| {
            FakeThreadEnvironment::default()
                .with_terminal(FakeTerminalHandle::new_with_immediate_exit(cx, 0))
        }));

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            settings.tool_permissions.tools.insert(
                TerminalTool::NAME.into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Deny),
                    always_allow: vec![],
                    always_deny: vec![],
                    always_confirm: vec![],
                    invalid_patterns: vec![],
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(crate::TerminalTool::new(project.clone(), environment));
        let (event_stream, _rx) = crate::ToolCallEventStream::test();

        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(crate::TerminalToolInput {
                    command: "echo hello".to_string(),
                    cd: ".".to_string(),
                    timeout_ms: None,
                    ..Default::default()
                }),
                event_stream,
                cx,
            )
        });

        // tool-specific default: deny is respected even with global default: allow
        let result = task.await;
        assert!(
            result.is_err(),
            "expected command to be blocked by tool-specific deny default"
        );
        let err_msg = result.unwrap_err().to_lowercase();
        assert!(
            err_msg.contains("disabled"),
            "error should mention the tool is disabled, got: {err_msg}"
        );
    }
}

#[gpui::test]
async fn test_ask_user_elicitation_references_scoped_tool_call_id(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    &json!({
                        "agent": {
                            "profiles": {
                                "ask-user": {
                                    "name": "Ask User",
                                    "tools": { AskUserTool::NAME: true }
                                }
                            }
                        }
                    })
                    .to_string(),
                    cx,
                )
                .result()
                .expect("test settings should parse");
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "a": {} })).await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
        thread.set_profile(AgentProfileId("ask-user".into()), cx);
    });
    cx.run_until_parked();

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["Prompt".into()], cx)
    });
    cx.run_until_parked();
    let ask_user_input = AskUserToolInput {
        question: "Which directory should we explore?".to_string(),
        options: Vec::new(),
        allow_free_text: true,
    };
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "call_1".into(),
            name: AskUserTool::NAME.into(),
            raw_input: serde_json::to_string(&ask_user_input).unwrap(),
            input: language_model::LanguageModelToolUseInput::Json(
                serde_json::to_value(&ask_user_input).unwrap(),
            ),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let (tool_call_id, elicitation_id) = acp_thread.read_with(cx, |thread, _| {
        let tool_call_id = thread
            .entries()
            .iter()
            .find_map(|entry| match entry {
                AgentThreadEntry::ToolCall(tool_call) => Some(tool_call.id.clone()),
                _ => None,
            })
            .expect("ask_user tool call should be rendered");
        let elicitation_id = thread
            .entries()
            .iter()
            .find_map(|entry| match entry {
                AgentThreadEntry::Elicitation(id) => Some(id.clone()),
                _ => None,
            })
            .expect("ask_user elicitation should be rendered");
        let (_, elicitation) = thread
            .elicitation(&elicitation_id)
            .expect("elicitation should be stored");
        let acp_v2::ElicitationScope::Session(scope) = elicitation.request.scope() else {
            panic!("ask_user elicitation should be session-scoped");
        };
        assert_ne!(tool_call_id, acp_v2::ToolCallId::new("call_1"));
        assert_eq!(
            scope.tool_call_id.as_ref().map(|id| &id.0),
            Some(&tool_call_id.0),
            "the elicitation must reference the tool card's scoped id"
        );
        (tool_call_id, elicitation_id)
    });

    acp_thread.update(cx, |thread, cx| {
        thread.respond_to_elicitation(
            &elicitation_id,
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                acp_v2::ElicitationAcceptAction::new().content(
                    agent_client_protocol::schema::IndexMap::from([(
                        "other".to_string(),
                        acp_v2::ElicitationContentValue::from("delve into src"),
                    )]),
                ),
            )),
            cx,
        );
    });
    cx.run_until_parked();

    acp_thread.read_with(cx, |thread, _| {
        let tool_call_entry = thread
            .entries()
            .iter()
            .find(|entry| {
                matches!(entry, AgentThreadEntry::ToolCall(tool_call) if tool_call.id == tool_call_id)
            })
            .expect("ask_user tool call should still be present");
        assert!(
            thread.is_user_authored_scroll_target(tool_call_entry),
            "the answered ask_user tool call should be a scroll-to-user-message target"
        );
    });

    fake.send_last_text(&model, "Exploring src");
    fake.end_last(&model);
    send.await.unwrap();
}

#[gpui::test]
async fn test_spawn_agent_tool_forwards_explicit_model(cx: &mut TestAppContext) {
    init_test(cx);

    let environment = Rc::new(
        FakeThreadEnvironment::default().with_subagent(FakeSubagentHandle {
            session_id: acp_v2::SessionId::new("subagent-id"),
            send_task: Task::ready("done".to_string()).shared(),
        }),
    );
    #[allow(clippy::arc_with_non_send_sync)]
    let tool = Arc::new(SpawnAgentTool::new(environment.clone()));
    let (event_stream, _rx) = ToolCallEventStream::test();

    let result = cx
        .update(|cx| {
            tool.run(
                ToolInput::resolved(SpawnAgentToolInput {
                    label: "task".to_string(),
                    message: "prompt".to_string(),
                    session_id: None,
                    model: Some("fake-corp/cheap-model".to_string()),
                    run_in_background: false,
                }),
                event_stream,
                cx,
            )
        })
        .await;

    assert!(matches!(result, Ok(SpawnAgentToolOutput::Success { .. })));
    assert_eq!(
        environment.subagent_models(),
        vec![Some(AgentModelId::from(
            "fake-corp/cheap-model".to_string()
        ))]
    );
}

#[gpui::test]
async fn test_spawn_agent_tool_rejects_model_when_resuming(cx: &mut TestAppContext) {
    init_test(cx);

    let environment = Rc::new(FakeThreadEnvironment::default());
    #[allow(clippy::arc_with_non_send_sync)]
    let tool = Arc::new(SpawnAgentTool::new(environment));
    let (event_stream, _rx) = ToolCallEventStream::test();

    let result = cx
        .update(|cx| {
            tool.run(
                ToolInput::resolved(SpawnAgentToolInput {
                    label: "task".to_string(),
                    message: "prompt".to_string(),
                    session_id: Some(acp_v2::SessionId::new("subagent-id")),
                    model: Some("fake-corp/other-model".to_string()),
                    run_in_background: false,
                }),
                event_stream,
                cx,
            )
        })
        .await;

    let Err(SpawnAgentToolOutput::Error { error, .. }) = result else {
        panic!("expected model override on resumed session to fail");
    };
    assert_eq!(
        error,
        "model cannot be changed when resuming a subagent session"
    );
}

#[gpui::test]
async fn test_subagent_tool_call_end_to_end(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");

    // Ensure empty threads are not saved, even if they get mutated.
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["Prompt".into()], cx)
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: false,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        thread
            .running_subagent_ids(cx)
            .get(0)
            .expect("subagent thread should be running")
            .clone()
    });
    thread.read_with(cx, |thread, cx| {
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1, "an agent within the turn is listed too");
        assert_eq!(active[0].session_id, subagent_session_id);
        assert!(!active[0].in_background);
    });

    let subagent_thread = agent.read_with(cx, |agent, _cx| {
        agent
            .sessions
            .get(&subagent_session_id)
            .expect("subagent session should exist")
            .acp_thread
            .upgrade()
            .expect("subagent thread should be alive")
    });
    acp_thread.read_with(cx, |parent, _| {
        assert_eq!(
            parent.subagent(&subagent_session_id),
            Some(&subagent_thread),
            "the parent thread owns the spawned subagent"
        );
    });

    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "subagent task response");
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    assert_eq!(
        subagent_thread.read_with(cx, |thread, cx| thread.to_markdown(cx)),
        indoc! {"
            ## User

            subagent task prompt

            ## Assistant

            subagent task response

        "}
    );

    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "Response");
    fake.end_stream(&model, &request);

    send.await.unwrap();

    assert_eq!(
        acp_thread.read_with(cx, |thread, cx| thread.to_markdown(cx)),
        indoc! {r#"
            ## User

            Prompt

            ## Assistant

            spawning subagent

            **Tool Call: label**
            Status: Completed

            subagent task response

            ## Assistant

            Response

        "#},
    );
}

#[test]
fn test_background_agent_result_names_its_sender() {
    assert_eq!(
        background_result_source(
            "<background_agent_result session_id=\"abc\" status=\"completed\">\ndone"
        ),
        Some(BackgroundResultSource::Agent(acp_v2::SessionId::new("abc")))
    );
    assert_eq!(
        background_result_source(&background_command_result_message(
            &acp_v2::TerminalId::new("term"),
            "make",
            "ok"
        )),
        Some(BackgroundResultSource::Command(Some(
            acp_v2::TerminalId::new("term")
        )))
    );
    assert_eq!(
        background_result_source("<background_command_result>\nCommand: make"),
        Some(BackgroundResultSource::Command(None))
    );
    assert_eq!(background_result_source("a message from the user"), None);
}

#[test]
fn test_background_result_status() {
    let terminal_id = acp_v2::TerminalId::new("term");
    assert_eq!(
        background_result_status(&crate::stopped_background_command_message(
            &terminal_id,
            "make"
        )),
        Some("stopped")
    );
    assert_eq!(
        background_result_status(&crate::interrupted_background_command_message(
            &terminal_id,
            "make"
        )),
        Some("interrupted")
    );
    assert_eq!(
        background_result_status(
            "<background_agent_result session_id=\"abc\" status=\"completed\">\ndone"
        ),
        Some("completed")
    );
    // A finished command's message has no status, and a status in its output
    // is not the message's.
    assert_eq!(
        background_result_status(&background_command_result_message(
            &terminal_id,
            "make",
            "status=\"stopped\""
        )),
        None
    );
    assert_eq!(background_result_status("status=\"stopped\">"), None);
}

#[gpui::test]
async fn test_stop_background_command_kills_it_and_returns_its_output(cx: &mut TestAppContext) {
    use crate::ThreadEnvironment as _;

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let store = cx.new(ThreadStore::new);
    let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs, cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));
    let acp_thread = cx
        .update(|cx| connection.new_session(project, PathList::new(&[Path::new("")]), cx))
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let environment = NativeThreadEnvironment {
        agent: agent.downgrade(),
        thread: thread.downgrade(),
        acp_thread: acp_thread.downgrade(),
    };

    let terminal = Rc::new(cx.update(|cx| FakeTerminalHandle::new_never_exits(cx)));
    let terminal_id = acp_v2::TerminalId::new("fake_terminal");
    cx.update(|cx| {
        environment.register_background_command(
            terminal_id.clone(),
            "make".to_string(),
            terminal.clone() as Rc<dyn crate::TerminalHandle>,
            cx,
        )
    });
    thread.read_with(cx, |thread, _| {
        assert!(thread.has_background_work());
        let commands = thread.background_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].0, terminal_id);
        assert_eq!(commands[0].1.as_ref(), "make");
    });

    let output = cx
        .update(|cx| environment.stop_background_command(terminal_id.clone(), cx))
        .await
        .unwrap();
    assert!(terminal.was_killed());
    assert!(output.contains("partial output"), "{output}");

    // The terminal tool's own task sees the command exit next. It is told that
    // the agent stopped the command, so that it does not report it again.
    assert!(cx.update(|cx| environment.background_command_finished(&terminal_id, cx)));
    thread.read_with(cx, |thread, _| {
        assert!(!thread.has_background_work());
        assert!(thread.background_commands().is_empty());
    });

    let error = cx
        .update(|cx| environment.stop_background_command(terminal_id.clone(), cx))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("fake_terminal"), "{error}");
}

#[gpui::test]
async fn test_command_output_reads_a_running_background_command(cx: &mut TestAppContext) {
    use crate::ThreadEnvironment as _;

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let store = cx.new(ThreadStore::new);
    let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs, cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));
    let acp_thread = cx
        .update(|cx| connection.new_session(project, PathList::new(&[Path::new("")]), cx))
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let environment = Rc::new(NativeThreadEnvironment {
        agent: agent.downgrade(),
        thread: thread.downgrade(),
        acp_thread: acp_thread.downgrade(),
    });
    #[allow(clippy::arc_with_non_send_sync)]
    let tool = Arc::new(crate::CommandOutputTool::new(environment.clone()));
    let read_output =
        |head_lines: Option<usize>, tail_lines: Option<usize>, cx: &mut TestAppContext| {
            let (event_stream, _rx) = ToolCallEventStream::test();
            cx.update(|cx| {
                tool.clone().run(
                    ToolInput::resolved(crate::CommandOutputToolInput {
                        terminal_id: "fake_terminal".to_string(),
                        head_lines,
                        tail_lines,
                    }),
                    event_stream,
                    cx,
                )
            })
        };

    let terminal = Rc::new(cx.update(|cx| {
        FakeTerminalHandle::new_never_exits(cx).with_output(ProcessOutput::new(
            "compiling a\ncompiling b\ncompiling c",
            false,
        ))
    }));
    let terminal_id = acp_v2::TerminalId::new("fake_terminal");
    cx.update(|cx| {
        environment.register_background_command(
            terminal_id.clone(),
            "make".to_string(),
            terminal.clone() as Rc<dyn crate::TerminalHandle>,
            cx,
        )
    });

    let output = read_output(None, None, cx).await.unwrap();
    assert!(output.contains("still running"), "{output}");
    assert!(
        output.contains("compiling a\ncompiling b\ncompiling c"),
        "{output}"
    );

    let output = read_output(None, Some(1), cx).await.unwrap();
    assert!(output.contains("compiling c"), "{output}");
    assert!(!output.contains("compiling b"), "{output}");

    // Reading the output leaves the command running.
    assert!(!terminal.was_killed());
    thread.read_with(cx, |thread, _| assert!(thread.has_background_work()));

    // Once the command finished, its result is delivered as a message instead.
    cx.update(|cx| environment.background_command_finished(&terminal_id, cx));
    let error = read_output(None, None, cx).await.unwrap_err();
    assert!(error.contains("fake_terminal"), "{error}");
}

#[gpui::test]
async fn test_command_output_returns_the_end_of_a_long_output(cx: &mut TestAppContext) {
    use crate::ThreadEnvironment as _;

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
    let store = cx.new(ThreadStore::new);
    let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs, cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));
    let acp_thread = cx
        .update(|cx| connection.new_session(project, PathList::new(&[Path::new("")]), cx))
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let environment = Rc::new(NativeThreadEnvironment {
        agent: agent.downgrade(),
        thread: thread.downgrade(),
        acp_thread: acp_thread.downgrade(),
    });

    // Well over the 16 KB the tool returns without `head_lines`/`tail_lines`.
    let long_output = (0..5000)
        .map(|ix| format!("line {ix}"))
        .collect::<Vec<_>>()
        .join("\n");
    let terminal = Rc::new(cx.update(|cx| {
        FakeTerminalHandle::new_never_exits(cx).with_output(ProcessOutput::new(long_output, false))
    }));
    cx.update(|cx| {
        environment.register_background_command(
            acp_v2::TerminalId::new("fake_terminal"),
            "make".to_string(),
            terminal as Rc<dyn crate::TerminalHandle>,
            cx,
        )
    });

    #[allow(clippy::arc_with_non_send_sync)]
    let tool = Arc::new(crate::CommandOutputTool::new(environment));
    let (event_stream, _rx) = ToolCallEventStream::test();
    let output = cx
        .update(|cx| {
            tool.run(
                ToolInput::resolved(crate::CommandOutputToolInput {
                    terminal_id: "fake_terminal".to_string(),
                    head_lines: None,
                    tail_lines: None,
                }),
                event_stream,
                cx,
            )
        })
        .await
        .unwrap();
    assert!(output.contains("too long"), "{output}");
    assert!(output.contains("line 4999"), "{output}");
    assert!(!output.contains("line 0\n"), "{output}");
    assert!(output.len() < 17 * 1024, "{}", output.len());
}

#[gpui::test]
async fn test_stop_agent_after_current_step_reports_the_agent_as_stopped(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    // The parent and the subagent share a model, so tell their requests apart
    // by the parent's prompt, which the subagent never sees.
    let is_parent_request = |request: &language_model::LanguageModelRequest| {
        request
            .messages
            .iter()
            .any(|message| message.string_contents().contains("PARENT_MARKER"))
    };

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(
            acp_thread.clone(),
            vec!["PARENT_MARKER".into()],
            cx,
        )
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: true,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);
    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1);
        active[0].session_id.clone()
    });
    let pending = fake.pending_completions_for(&model);
    assert!(
        pending.iter().any(|request| !is_parent_request(request)),
        "the subagent should be running"
    );
    let parent_request = pending
        .iter()
        .find(|request| is_parent_request(request))
        .expect("the parent's turn should continue after the tool call")
        .clone();

    let subagent_request = pending
        .iter()
        .find(|request| !is_parent_request(request))
        .expect("the subagent should be running")
        .clone();

    let stop_tool_input = StopAgentToolInput {
        session_id: subagent_session_id.to_string(),
        after_current_step: true,
    };
    let stop_tool_use = LanguageModelToolUse {
        id: "stop_1".into(),
        name: StopAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&stop_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&stop_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &parent_request,
        LanguageModelCompletionEvent::ToolUse(stop_tool_use),
    );
    fake.end_stream(&model, &parent_request);
    cx.run_until_parked();

    thread.read_with(cx, |thread, cx| {
        assert_eq!(
            thread.active_subagents(cx).len(),
            1,
            "the subagent finishes the step it is on first"
        );
    });
    let after_stop = fake
        .pending_completions_for(&model)
        .into_iter()
        .filter(|request| is_parent_request(request))
        .last()
        .expect("the parent's turn should continue after asking the agent to stop");
    fake.send_text(&model, &after_stop, "Done");
    fake.end_stream(&model, &after_stop);
    send.await.unwrap();
    cx.run_until_parked();

    // The subagent's step calls a tool, so its turn would go on from here.
    fake.send_text(&model, &subagent_request, "working on it");
    let step_tool_use = LanguageModelToolUse {
        id: "step_1".into(),
        name: "no_such_tool".into(),
        raw_input: "{}".to_string(),
        input: language_model::LanguageModelToolUseInput::Json(json!({})),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &subagent_request,
        LanguageModelCompletionEvent::ToolUse(step_tool_use),
    );
    fake.end_stream(&model, &subagent_request);
    cx.run_until_parked();

    thread.read_with(cx, |thread, cx| {
        assert!(
            thread.active_subagents(cx).is_empty(),
            "the subagent should have stopped after its step"
        );
    });
    let pending = fake.pending_completions_for(&model);
    assert!(
        pending.iter().all(|request| is_parent_request(request)),
        "the subagent should not have started another step"
    );
    let delivery = pending
        .into_iter()
        .find(|request| is_parent_request(request))
        .expect("the subagent's last message should start a new turn on the parent");
    let delivered = delivery
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(delivered.contains("status=\"stopped\""), "{delivered}");
    assert!(delivered.contains("working on it"), "{delivered}");

    fake.send_text(&model, &delivery, "Thanks");
    fake.end_stream(&model, &delivery);
    cx.run_until_parked();
}

#[gpui::test]
async fn test_stop_agent_stops_a_background_subagent_without_a_result_message(
    cx: &mut TestAppContext,
) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    // The parent and the subagent share a model, so tell their requests apart
    // by the parent's prompt, which the subagent never sees.
    let is_parent_request = |request: &language_model::LanguageModelRequest| {
        request
            .messages
            .iter()
            .any(|message| message.string_contents().contains("PARENT_MARKER"))
    };

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(
            acp_thread.clone(),
            vec!["PARENT_MARKER".into()],
            cx,
        )
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: true,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);
    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1);
        active[0].session_id.clone()
    });
    let pending = fake.pending_completions_for(&model);
    assert!(
        pending.iter().any(|request| !is_parent_request(request)),
        "the subagent should be running"
    );
    let parent_request = pending
        .iter()
        .find(|request| is_parent_request(request))
        .expect("the parent's turn should continue after the tool call")
        .clone();

    let stop_tool_input = StopAgentToolInput {
        session_id: subagent_session_id.to_string(),
        after_current_step: false,
    };
    let stop_tool_use = LanguageModelToolUse {
        id: "stop_1".into(),
        name: StopAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&stop_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&stop_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &parent_request,
        LanguageModelCompletionEvent::ToolUse(stop_tool_use),
    );
    fake.end_stream(&model, &parent_request);
    cx.run_until_parked();

    thread.read_with(cx, |thread, cx| {
        assert!(
            thread.active_subagents(cx).is_empty(),
            "the subagent should have been stopped"
        );
    });

    // The outcome of the stop is the tool call's result, within the same turn.
    let after_stop = fake
        .pending_completions_for(&model)
        .into_iter()
        .filter(|request| is_parent_request(request))
        .last()
        .expect("the parent's turn should continue after stopping the agent");
    let sent = after_stop
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(sent.contains("The agent was stopped"), "{sent}");

    fake.send_text(&model, &after_stop, "Done");
    fake.end_stream(&model, &after_stop);
    send.await.unwrap();
    cx.run_until_parked();

    let reported_back = fake
        .pending_completions_for(&model)
        .iter()
        .flat_map(|request| request.messages.iter())
        .any(|message| {
            message
                .string_contents()
                .contains("<background_agent_result")
        });
    assert!(
        !reported_back,
        "an agent stopped at once should not report back with a new message"
    );
}

#[gpui::test]
async fn test_background_subagent_result_starts_a_turn_on_the_idle_parent(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    // The parent and the subagent share a model, so tell their requests apart
    // by the parent's prompt, which the subagent never sees.
    let is_parent_request = |request: &language_model::LanguageModelRequest| {
        request
            .messages
            .iter()
            .any(|message| message.string_contents().contains("PARENT_MARKER"))
    };

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(
            acp_thread.clone(),
            vec!["PARENT_MARKER".into()],
            cx,
        )
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: true,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);
    cx.run_until_parked();

    thread.read_with(cx, |thread, cx| {
        assert!(
            thread.running_subagent_ids(cx).is_empty(),
            "a background subagent is not tied to the parent's turn"
        );
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1);
        assert!(active[0].in_background);
    });

    // The tool call returned without waiting, so the parent's turn goes on
    // while the subagent works.
    let pending = fake.pending_completions_for(&model);
    let parent_request = pending
        .iter()
        .find(|request| is_parent_request(request))
        .expect("the parent's turn should continue after the tool call")
        .clone();
    let subagent_request = pending
        .iter()
        .find(|request| !is_parent_request(request))
        .expect("the subagent should be running")
        .clone();

    fake.send_text(&model, &parent_request, "Carrying on");
    fake.end_stream(&model, &parent_request);
    send.await.unwrap();
    cx.run_until_parked();
    thread.read_with(cx, |thread, cx| {
        assert_eq!(
            thread.active_subagents(cx).len(),
            1,
            "the subagent outlives the turn that started it"
        );
    });

    fake.send_text(&model, &subagent_request, "subagent task response");
    fake.end_stream(&model, &subagent_request);
    cx.run_until_parked();

    let delivery = fake
        .pending_completions_for(&model)
        .into_iter()
        .find(|request| is_parent_request(request))
        .expect("the subagent's result should start a new turn on the parent");
    let delivered = delivery
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("<background_agent_result"),
        "{delivered}"
    );
    assert!(delivered.contains("subagent task response"), "{delivered}");
    assert!(delivered.contains("not written by the user"), "{delivered}");

    fake.send_text(&model, &delivery, "Thanks");
    fake.end_stream(&model, &delivery);
    cx.run_until_parked();

    thread.read_with(cx, |thread, cx| {
        assert!(thread.active_subagents(cx).is_empty());
    });
}

/// A parent thread whose turn has just started a subagent in the background.
/// The parent's turn and the subagent's first request both wait on the model.
struct BackgroundSubagentTest {
    fake: Arc<FakeLanguageModelProvider>,
    model: language_model::LanguageModel,
    agent: Entity<NativeAgent>,
    thread: Entity<Thread>,
    subagent_session_id: acp_v2::SessionId,
    parent_request: LanguageModelRequest,
    subagent_request: LanguageModelRequest,
    _project: Entity<Project>,
    _acp_thread: Entity<acp_thread::AcpThread>,
}

/// The parent and the subagent share a model, so their requests are told apart
/// by the parent's prompt, which the subagent never sees.
fn is_parent_request(request: &LanguageModelRequest) -> bool {
    request_text(request).contains("PARENT_MARKER")
}

fn request_text(request: &LanguageModelRequest) -> String {
    request
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n")
}

fn spawn_agent_tool_use(id: &str, input: SpawnAgentToolInput) -> LanguageModelToolUse {
    LanguageModelToolUse {
        id: id.into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    }
}

/// Also returns the parent's turn, which resolves once it ends.
async fn start_background_subagent(
    cx: &mut TestAppContext,
) -> (BackgroundSubagentTest, Task<Result<acp_v2::StopReason>>) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "a": { "b.md": "Lorem" } }))
        .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(
            acp_thread.clone(),
            vec!["PARENT_MARKER".into()],
            cx,
        )
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(spawn_agent_tool_use(
            "subagent_1",
            SpawnAgentToolInput {
                label: "label".to_string(),
                message: "subagent task prompt".to_string(),
                session_id: None,
                model: None,
                run_in_background: true,
            },
        )),
    );
    fake.end_stream(&model, &request);
    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1);
        active[0].session_id.clone()
    });
    let pending = fake.pending_completions_for(&model);
    let parent_request = pending
        .iter()
        .find(|request| is_parent_request(request))
        .expect("the parent's turn should continue after the tool call")
        .clone();
    let subagent_request = pending
        .iter()
        .find(|request| !is_parent_request(request))
        .expect("the subagent should be running")
        .clone();

    let test = BackgroundSubagentTest {
        fake,
        model,
        agent,
        thread,
        subagent_session_id,
        parent_request,
        subagent_request,
        _project: project,
        _acp_thread: acp_thread,
    };
    (test, send)
}

impl BackgroundSubagentTest {
    fn pending_parent_requests(&self) -> Vec<LanguageModelRequest> {
        self.fake
            .pending_completions_for(&self.model)
            .into_iter()
            .filter(|request| is_parent_request(request))
            .collect()
    }

    fn pending_subagent_requests(&self) -> Vec<LanguageModelRequest> {
        self.fake
            .pending_completions_for(&self.model)
            .into_iter()
            .filter(|request| !is_parent_request(request))
            .collect()
    }

    fn background_results(&self) -> Vec<LanguageModelRequest> {
        self.pending_parent_requests()
            .into_iter()
            .filter(|request| request_text(request).contains("<background_agent_result"))
            .collect()
    }

    /// Delivers the result of a command the subagent left running in the
    /// background, as the terminal tool does when the command finishes.
    fn finish_subagent_background_command(
        &self,
        output: &str,
        cx: &mut TestAppContext,
    ) -> Task<Result<()>> {
        let (thread, acp_thread) = self.agent.read_with(cx, |agent, _| {
            let session = agent.sessions.get(&self.subagent_session_id).unwrap();
            (session.thread.downgrade(), session.acp_thread.clone())
        });
        let agent = self.agent.downgrade();
        let message =
            background_command_result_message(&acp_v2::TerminalId::new("term"), "make", output);
        cx.update(|cx| {
            cx.spawn(async move |cx| {
                deliver_message_when_idle(agent, thread, acp_thread, message, cx).await
            })
        })
    }
}

#[gpui::test]
async fn test_follow_up_to_a_working_background_subagent_steers_it(cx: &mut TestAppContext) {
    let (test, send) = start_background_subagent(cx).await;
    let (fake, model) = (test.fake.clone(), test.model.clone());

    // The parent sends a follow-up while the subagent is on its first step.
    fake.send_event(
        &model,
        &test.parent_request,
        LanguageModelCompletionEvent::ToolUse(spawn_agent_tool_use(
            "follow_up_1",
            SpawnAgentToolInput {
                label: String::new(),
                message: "FOLLOW_UP_MARKER".to_string(),
                session_id: Some(test.subagent_session_id.clone()),
                model: None,
                run_in_background: true,
            },
        )),
    );
    fake.end_stream(&model, &test.parent_request);
    cx.run_until_parked();

    assert_eq!(
        test.pending_subagent_requests(),
        vec![test.subagent_request.clone()],
        "the follow-up must wait for the step under way instead of interrupting it"
    );
    let parent_request = test
        .pending_parent_requests()
        .pop()
        .expect("the parent's turn should continue after the follow-up");
    fake.send_text(&model, &parent_request, "Carrying on");
    fake.end_stream(&model, &parent_request);
    cx.run_until_parked();

    // The step calls a tool, so the turn would go on; it ends at that boundary
    // instead, to take the follow-up.
    fake.send_text(&model, &test.subagent_request, "FIRST_STEP_MARKER");
    fake.send_event(
        &model,
        &test.subagent_request,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "step_1".into(),
            name: "no_such_tool".into(),
            raw_input: "{}".to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_stream(&model, &test.subagent_request);
    cx.run_until_parked();

    assert!(
        test.background_results().is_empty(),
        "the run of the first message must not report on its own"
    );
    let follow_up = test
        .pending_subagent_requests()
        .pop()
        .expect("the follow-up should start the subagent's next turn");
    let follow_up_text = request_text(&follow_up);
    assert!(
        follow_up_text.contains("FIRST_STEP_MARKER"),
        "{follow_up_text}"
    );
    assert!(
        follow_up_text.contains("FOLLOW_UP_MARKER"),
        "{follow_up_text}"
    );

    fake.send_text(&model, &follow_up, "FINAL_ANSWER_MARKER");
    fake.end_stream(&model, &follow_up);
    cx.run_until_parked();
    send.await.unwrap();

    let results = test.background_results();
    assert_eq!(results.len(), 1, "one result covers both messages");
    let delivered = request_text(&results[0]);
    assert!(delivered.contains("status=\"completed\""), "{delivered}");
    assert!(delivered.contains("FINAL_ANSWER_MARKER"), "{delivered}");
    assert!(!delivered.contains("User canceled"), "{delivered}");

    fake.send_text(&model, &results[0], "Thanks");
    fake.end_stream(&model, &results[0]);
    cx.run_until_parked();
    assert!(fake.pending_completions_for(&model).is_empty());
    test.thread.read_with(cx, |thread, cx| {
        assert!(thread.active_subagents(cx).is_empty());
    });
}

#[gpui::test]
async fn test_background_result_reaching_a_working_subagent_belongs_to_its_run(
    cx: &mut TestAppContext,
) {
    let (test, send) = start_background_subagent(cx).await;
    let (fake, model) = (test.fake.clone(), test.model.clone());
    fake.send_text(&model, &test.parent_request, "Carrying on");
    fake.end_stream(&model, &test.parent_request);
    cx.run_until_parked();

    // A command the subagent left running finishes while it works.
    let delivery = test.finish_subagent_background_command("COMMAND_OUTPUT_MARKER", cx);
    cx.run_until_parked();
    assert_eq!(
        test.pending_subagent_requests(),
        vec![test.subagent_request.clone()],
        "the command's result must not interrupt the step under way"
    );

    fake.send_text(&model, &test.subagent_request, "FIRST_STEP_MARKER");
    fake.end_stream(&model, &test.subagent_request);
    cx.run_until_parked();

    assert!(
        test.background_results().is_empty(),
        "the run is not over while the command's result is on its way"
    );
    let after_command = test
        .pending_subagent_requests()
        .pop()
        .expect("the command's result should start the subagent's next turn");
    let after_command_text = request_text(&after_command);
    assert!(
        after_command_text.contains("COMMAND_OUTPUT_MARKER"),
        "{after_command_text}"
    );

    fake.send_text(&model, &after_command, "AFTER_COMMAND_MARKER");
    fake.end_stream(&model, &after_command);
    cx.run_until_parked();
    delivery.await.unwrap();
    send.await.unwrap();

    let results = test.background_results();
    assert_eq!(results.len(), 1);
    let delivered = request_text(&results[0]);
    assert!(delivered.contains("status=\"completed\""), "{delivered}");
    assert!(delivered.contains("AFTER_COMMAND_MARKER"), "{delivered}");
    assert!(!delivered.contains("User canceled"), "{delivered}");

    fake.send_text(&model, &results[0], "Thanks");
    fake.end_stream(&model, &results[0]);
    cx.run_until_parked();
    assert!(fake.pending_completions_for(&model).is_empty());
}

#[gpui::test]
async fn test_background_result_waking_an_idle_subagent_reaches_its_parent(
    cx: &mut TestAppContext,
) {
    let (test, send) = start_background_subagent(cx).await;
    let (fake, model) = (test.fake.clone(), test.model.clone());
    fake.send_text(&model, &test.parent_request, "Carrying on");
    fake.end_stream(&model, &test.parent_request);
    cx.run_until_parked();
    send.await.unwrap();
    fake.send_text(&model, &test.subagent_request, "FIRST_RESULT_MARKER");
    fake.end_stream(&model, &test.subagent_request);
    cx.run_until_parked();

    let results = test.background_results();
    assert_eq!(results.len(), 1);
    assert!(request_text(&results[0]).contains("FIRST_RESULT_MARKER"));
    fake.send_text(&model, &results[0], "Thanks");
    fake.end_stream(&model, &results[0]);
    cx.run_until_parked();
    test.thread.read_with(cx, |thread, cx| {
        assert!(thread.active_subagents(cx).is_empty());
    });

    // A command the subagent left running finishes after it reported back.
    let delivery = test.finish_subagent_background_command("COMMAND_OUTPUT_MARKER", cx);
    cx.run_until_parked();
    delivery.await.unwrap();

    test.thread.read_with(cx, |thread, cx| {
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1, "the woken subagent works for its parent");
        assert!(active[0].in_background);
    });
    let woken = test
        .pending_subagent_requests()
        .pop()
        .expect("the command's result should start a turn on the subagent");
    assert!(request_text(&woken).contains("COMMAND_OUTPUT_MARKER"));
    fake.send_text(&model, &woken, "WOKEN_RESULT_MARKER");
    fake.end_stream(&model, &woken);
    cx.run_until_parked();

    let results = test.background_results();
    assert_eq!(results.len(), 1);
    let delivered = request_text(&results[0]);
    assert!(delivered.contains("status=\"completed\""), "{delivered}");
    assert!(delivered.contains("WOKEN_RESULT_MARKER"), "{delivered}");

    fake.send_text(&model, &results[0], "Thanks");
    fake.end_stream(&model, &results[0]);
    cx.run_until_parked();
    assert!(fake.pending_completions_for(&model).is_empty());
    test.thread.read_with(cx, |thread, cx| {
        assert!(thread.active_subagents(cx).is_empty());
    });
}

#[gpui::test]
async fn test_subagent_waiting_for_its_background_command_reports_progress(
    cx: &mut TestAppContext,
) {
    let (test, send) = start_background_subagent(cx).await;
    let (fake, model) = (test.fake.clone(), test.model.clone());
    fake.send_text(&model, &test.parent_request, "Carrying on");
    fake.end_stream(&model, &test.parent_request);
    cx.run_until_parked();
    send.await.unwrap();

    let (subagent_thread, subagent_acp_thread) = test.agent.read_with(cx, |agent, _| {
        let session = agent.sessions.get(&test.subagent_session_id).unwrap();
        (session.thread.clone(), session.acp_thread.clone())
    });
    let subagent_acp_thread = subagent_acp_thread.upgrade().unwrap();
    let last_message =
        |request: &LanguageModelRequest| request.messages.last().unwrap().string_contents();

    // The subagent leaves a command running in the background and ends its turn
    // to wait for it.
    let terminal_id = acp_v2::TerminalId::new("term");
    subagent_thread.update(cx, |thread, cx| {
        let terminal = Rc::new(FakeTerminalHandle::new_never_exits(cx));
        thread.register_background_command(terminal_id.clone(), "make".into(), terminal, cx);
    });
    fake.send_text(&model, &test.subagent_request, "WAITING_MARKER");
    fake.end_stream(&model, &test.subagent_request);
    cx.run_until_parked();

    let results = test.background_results();
    assert_eq!(results.len(), 1);
    let update = last_message(&results[0]);
    assert!(update.contains("status=\"working\""), "{update}");
    assert!(update.contains("WAITING_MARKER"), "{update}");
    assert!(update.contains("progress update"), "{update}");
    test.thread.read_with(cx, |thread, cx| {
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1, "the subagent still works for its parent");
        assert!(active[0].in_background);
        assert!(thread.has_background_subagent(&test.subagent_session_id, cx));
    });
    subagent_acp_thread.read_with(cx, |thread, _| {
        assert!(
            thread.subagent_outcome_after(0).is_none(),
            "the end of a turn is not the outcome of the subagent's work"
        );
    });
    fake.send_text(&model, &results[0], "Noted");
    fake.end_stream(&model, &results[0]);
    cx.run_until_parked();

    // The command finishes, and its result wakes the subagent up.
    subagent_thread.update(cx, |thread, cx| {
        thread.background_command_finished(&terminal_id, cx)
    });
    let delivery = test.finish_subagent_background_command("COMMAND_OUTPUT_MARKER", cx);
    cx.run_until_parked();
    let woken = test
        .pending_subagent_requests()
        .pop()
        .expect("the command's result should start a turn on the subagent");
    assert!(request_text(&woken).contains("COMMAND_OUTPUT_MARKER"));
    fake.send_text(&model, &woken, "FINAL_MARKER");
    fake.end_stream(&model, &woken);
    cx.run_until_parked();
    delivery.await.unwrap();

    let results = test.background_results();
    assert_eq!(results.len(), 1);
    let delivered = last_message(&results[0]);
    assert!(delivered.contains("status=\"completed\""), "{delivered}");
    assert!(delivered.contains("FINAL_MARKER"), "{delivered}");
    subagent_acp_thread.read_with(cx, |thread, _| {
        assert!(matches!(
            thread.subagent_outcome_after(0),
            Some(acp_v2::StateUpdate::Idle(idle))
                if idle.stop_reason == Some(acp_v2::StopReason::EndTurn)
        ));
    });

    fake.send_text(&model, &results[0], "Thanks");
    fake.end_stream(&model, &results[0]);
    cx.run_until_parked();
    assert!(fake.pending_completions_for(&model).is_empty());
    test.thread.read_with(cx, |thread, cx| {
        assert!(thread.active_subagents(cx).is_empty());
    });
}

#[gpui::test]
async fn test_stopping_background_work_stops_a_subagent_and_a_command_on_the_idle_parent(
    cx: &mut TestAppContext,
) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    // The parent and the subagent share a model, so tell their requests apart
    // by the parent's prompt, which the subagent never sees.
    let is_parent_request = |request: &language_model::LanguageModelRequest| {
        request
            .messages
            .iter()
            .any(|message| message.string_contents().contains("PARENT_MARKER"))
    };

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(
            acp_thread.clone(),
            vec!["PARENT_MARKER".into()],
            cx,
        )
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: true,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);
    cx.run_until_parked();

    let parent_request = fake
        .pending_completions_for(&model)
        .into_iter()
        .find(|request| is_parent_request(request))
        .expect("the parent's turn should continue after the tool call");
    fake.send_text(&model, &parent_request, "Carrying on");
    fake.end_stream(&model, &parent_request);
    send.await.unwrap();
    cx.run_until_parked();

    // The parent is idle while its subagent works. This is the state in which
    // the sidebar shows the thread as running and offers to stop it.
    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        assert!(thread.has_background_work());
        let active = thread.active_subagents(cx);
        assert_eq!(active.len(), 1);
        active[0].session_id.clone()
    });

    // A command is left running in the background too, so that stopping the
    // thread leaves more than one notice.
    let terminal = Rc::new(cx.update(|cx| FakeTerminalHandle::new_never_exits(cx)));
    let terminal_id = acp_v2::TerminalId::new("term-1");
    thread.update(cx, |thread, cx| {
        thread.register_background_command(
            terminal_id.clone(),
            "make test".into(),
            terminal.clone() as Rc<dyn crate::TerminalHandle>,
            cx,
        );
    });

    // The conversation view takes the last entry to be the one each
    // `NewEntry` event announces, so each event has to find exactly one more
    // entry than the previous one did.
    let entries_at_new_entry = Rc::new(std::cell::RefCell::new(Vec::new()));
    let _new_entries = cx.update(|cx| {
        let entries_at_new_entry = entries_at_new_entry.clone();
        cx.subscribe(
            &acp_thread,
            move |thread, event: &acp_thread::AcpThreadEvent, cx| {
                if matches!(event, acp_thread::AcpThreadEvent::NewEntry) {
                    entries_at_new_entry
                        .borrow_mut()
                        .push(thread.read(cx).entries().len());
                }
            },
        )
    });
    let entries_before = acp_thread.read_with(cx, |thread, _| thread.entries().len());

    let stopped = thread.update(cx, |thread, cx| thread.stop_background_work(cx));
    // The thread stops counting the work as running at once, before the
    // subagent has wound down its turn and the command's process has exited,
    // so that the sidebar shows it as done when the user clicks Stop.
    thread.read_with(cx, |thread, cx| {
        assert!(!thread.has_background_work());
        assert!(thread.active_subagents(cx).is_empty());
        assert!(thread.background_commands().is_empty());
    });
    stopped.await;
    cx.run_until_parked();
    assert!(terminal.was_killed());

    // The terminal tool's own task sees the command exit next. It is told not
    // to deliver the result, which would start a turn.
    assert!(thread.update(cx, |thread, cx| {
        thread.background_command_finished(&terminal_id, cx)
    }));
    thread.read_with(cx, |thread, cx| {
        assert!(
            thread.active_subagents(cx).is_empty(),
            "the subagent should have been stopped"
        );
        assert!(!thread.has_background_work());
    });
    assert!(
        !fake
            .pending_completions_for(&model)
            .iter()
            .any(|request| is_parent_request(request)),
        "stopping the background work should not start a turn on the parent"
    );

    // Both notices are shown in the thread right away, as they are once the
    // thread is reopened, rather than only reaching the model.
    assert_eq!(
        *entries_at_new_entry.borrow(),
        vec![entries_before + 1, entries_before + 2]
    );
    let shown = acp_thread.read_with(cx, |thread, _| {
        thread.entries()[entries_before..]
            .iter()
            .map(|entry| {
                let message = entry
                    .user_message()
                    .expect("each notice should be shown as a user message");
                match message.content.source_blocks().first() {
                    Some(acp_v2::ContentBlock::Text(text)) => text.text.clone(),
                    _ => panic!("the notice should be shown as text"),
                }
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert_eq!(
        background_result_source(&shown[0]),
        Some(BackgroundResultSource::Agent(subagent_session_id))
    );
    assert_eq!(
        background_result_source(&shown[1]),
        Some(BackgroundResultSource::Command(Some(terminal_id)))
    );
    for notice in &shown {
        assert!(notice.contains("status=\"stopped\""), "{notice}");
        assert!(notice.contains("The user stopped this thread"), "{notice}");
    }
    // The model reads the same notices.
    assert_eq!(
        thread.read_with(cx, |thread, _| last_user_text(thread)),
        shown[1]
    );
}

#[gpui::test]
async fn test_stopping_background_work_kills_commands_without_a_result_message(
    cx: &mut TestAppContext,
) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let terminal = Rc::new(cx.update(|cx| FakeTerminalHandle::new_never_exits(cx)));
    let terminal_id = acp_v2::TerminalId::new("term-1");
    thread.update(cx, |thread, cx| {
        thread.register_background_command(
            terminal_id.clone(),
            "make test".into(),
            terminal.clone() as Rc<dyn crate::TerminalHandle>,
            cx,
        );
    });

    thread
        .update(cx, |thread, cx| thread.stop_background_work(cx))
        .await;
    cx.run_until_parked();
    assert!(terminal.was_killed());

    // The terminal tool's own task sees the command exit next. It is told not
    // to deliver the result, which would start a turn.
    assert!(thread.update(cx, |thread, cx| {
        thread.background_command_finished(&terminal_id, cx)
    }));
    let notice = thread.read_with(cx, |thread, _| {
        assert!(!thread.has_background_work());
        last_user_text(thread)
    });
    assert_eq!(
        background_result_source(&notice),
        Some(BackgroundResultSource::Command(Some(terminal_id.clone())))
    );
    assert!(notice.contains("status=\"stopped\""), "{notice}");
    assert!(notice.contains("Command: make test"), "{notice}");
    assert!(
        fake.pending_completions_for(&model).is_empty(),
        "stopping the command should not start a turn"
    );

    // With nothing left running, stopping again leaves no second notice.
    thread
        .update(cx, |thread, cx| thread.stop_background_work(cx))
        .await;
    assert_eq!(
        thread.read_with(cx, |thread, _| last_user_text(thread)),
        notice
    );

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["What happened?"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let request = fake
        .pending_completions_for(&model)
        .pop()
        .expect("the user's message should start a turn");
    let sent = request
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n");
    let notice_at = sent
        .find("<background_command_result terminal_id=\"term-1\"")
        .unwrap_or_else(|| panic!("the model should read the notice: {sent}"));
    let question_at = sent.find("What happened?").unwrap();
    assert!(
        notice_at < question_at,
        "the notice should come before the user's message: {sent}"
    );
}

#[gpui::test]
async fn test_subagent_tool_output_does_not_include_thinking(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");

    // Ensure empty threads are not saved, even if they get mutated.
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["Prompt".into()], cx)
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: false,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        thread
            .running_subagent_ids(cx)
            .get(0)
            .expect("subagent thread should be running")
            .clone()
    });

    let subagent_thread = agent.read_with(cx, |agent, _cx| {
        agent
            .sessions
            .get(&subagent_session_id)
            .expect("subagent session should exist")
            .acp_thread
            .upgrade()
            .expect("subagent thread should be alive")
    });

    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "subagent task response 1");
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::Thinking {
            text: "thinking more about the subagent task".into(),
            signature: None,
        },
    );
    fake.send_text(&model, &request, "subagent task response 2");
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    assert_eq!(
        subagent_thread.read_with(cx, |thread, cx| thread.to_markdown(cx)),
        indoc! {"
            ## User

            subagent task prompt

            ## Assistant

            subagent task response 1

            <thinking>
            thinking more about the subagent task
            </thinking>

            subagent task response 2

        "}
    );

    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "Response");
    fake.end_stream(&model, &request);

    send.await.unwrap();

    assert_eq!(
        acp_thread.read_with(cx, |thread, cx| thread.to_markdown(cx)),
        indoc! {r#"
            ## User

            Prompt

            ## Assistant

            spawning subagent

            **Tool Call: label**
            Status: Completed

            subagent task response 1

            subagent task response 2

            ## Assistant

            Response

        "#},
    );
}

#[gpui::test]
async fn test_subagent_tool_call_cancellation_during_task_prompt(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("fake");

    // Ensure empty threads are not saved, even if they get mutated.
    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["Prompt".into()], cx)
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: false,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        thread
            .running_subagent_ids(cx)
            .get(0)
            .expect("subagent thread should be running")
            .clone()
    });
    let subagent_acp_thread = agent.read_with(cx, |agent, _cx| {
        agent
            .sessions
            .get(&subagent_session_id)
            .expect("subagent session should exist")
            .acp_thread
            .upgrade()
            .expect("subagent thread should be alive")
    });

    // fake.send_last_text(&model, "subagent task response");
    // fake.end_last(&model);

    // cx.run_until_parked();

    acp_thread
        .update(cx, |thread, cx| thread.cancel(cx))
        .await
        .expect("cancellation succeeds");

    cx.run_until_parked();

    send.await.unwrap();

    acp_thread.read_with(cx, |thread, cx| {
        assert_eq!(thread.status(), ThreadStatus::Idle);
        assert_eq!(
            thread.to_markdown(cx),
            indoc! {"
                ## User

                Prompt

                ## Assistant

                spawning subagent

                **Tool Call: label**
                Status: Canceled

            "}
        );
    });
    subagent_acp_thread.read_with(cx, |thread, cx| {
        assert_eq!(thread.status(), ThreadStatus::Idle);
        assert_eq!(
            thread.to_markdown(cx),
            indoc! {"
                ## User

                subagent task prompt

            "}
        );
    });
}

#[gpui::test]
async fn test_subagent_tool_resume_session(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");

    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    // === First turn: create subagent ===
    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["First prompt".into()], cx)
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "initial task".to_string(),
        message: "do the first task".to_string(),
        session_id: None,
        model: None,
        run_in_background: false,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        thread
            .running_subagent_ids(cx)
            .get(0)
            .expect("subagent thread should be running")
            .clone()
    });

    let subagent_acp_thread = agent.read_with(cx, |agent, _cx| {
        agent
            .sessions
            .get(&subagent_session_id)
            .expect("subagent session should exist")
            .acp_thread
            .upgrade()
            .expect("subagent thread should be alive")
    });

    // Subagent responds
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "first task response");
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    // Parent model responds to complete first turn
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "First response");
    fake.end_stream(&model, &request);

    send.await.unwrap();

    // Verify subagent is no longer running
    thread.read_with(cx, |thread, cx| {
        assert!(
            thread.running_subagent_ids(cx).is_empty(),
            "subagent should not be running after completion"
        );
    });

    // === Second turn: resume subagent with session_id ===
    let send2 = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["Follow up".into()], cx)
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "resuming subagent");
    let resume_tool_input = SpawnAgentToolInput {
        label: "follow-up task".to_string(),
        message: "do the follow-up task".to_string(),
        session_id: Some(subagent_session_id.clone()),
        model: None,
        run_in_background: false,
    };
    let resume_tool_use = LanguageModelToolUse {
        id: "subagent_2".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&resume_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&resume_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(resume_tool_use),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    // Subagent should be running again with the same session
    thread.read_with(cx, |thread, cx| {
        let running = thread.running_subagent_ids(cx);
        assert_eq!(running.len(), 1, "subagent should be running");
        assert_eq!(running[0], subagent_session_id, "should be same session");
    });
    acp_thread.read_with(cx, |parent, _| {
        assert_eq!(
            parent.subagents().collect::<Vec<_>>(),
            [&subagent_acp_thread],
            "resuming keeps the one registered subagent"
        );
    });

    // Subagent responds to follow-up
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "follow-up task response");
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    // Parent model responds to complete second turn
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "Second response");
    fake.end_stream(&model, &request);

    send2.await.unwrap();

    // Verify subagent is no longer running
    thread.read_with(cx, |thread, cx| {
        assert!(
            thread.running_subagent_ids(cx).is_empty(),
            "subagent should not be running after resume completion"
        );
    });

    // Verify the subagent's acp thread has both conversation turns
    assert_eq!(
        subagent_acp_thread.read_with(cx, |thread, cx| thread.to_markdown(cx)),
        indoc! {"
            ## User

            do the first task

            ## Assistant

            first task response

            ## User

            do the follow-up task

            ## Assistant

            follow-up task response

        "}
    );
}

#[gpui::test]
async fn test_subagent_thread_inherits_parent_thread_properties(cx: &mut TestAppContext) {
    let fake = init_test(cx);

    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    let model = fake.model("fake");

    let parent_thread = cx.new(|cx| {
        Thread::new(
            project.clone(),
            project_context,
            context_server_registry,
            Templates::new(),
            Some(model.clone()),
            cx,
        )
    });

    let subagent_thread = cx.new(|cx| Thread::new_subagent(&parent_thread, None, cx));
    subagent_thread.read_with(cx, |subagent_thread, cx| {
        assert!(subagent_thread.is_subagent());
        assert_eq!(subagent_thread.depth(), 1);
        assert_eq!(
            subagent_thread.model().map(|model| model.id()),
            Some(model.id())
        );
        assert_eq!(
            subagent_thread.parent_thread_id(),
            Some(parent_thread.read(cx).id().clone())
        );

        let request = subagent_thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .unwrap();
        assert_eq!(request.intent, Some(CompletionIntent::Subagent));
    });
}

#[gpui::test]
async fn test_subagent_thread_model_selection(cx: &mut TestAppContext) {
    let fake = init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    let parent_model = fake.model("fake");
    let provider = Arc::new(FakeLanguageModelProvider::new(
        LanguageModelProviderId::from("fake-corp".to_string()),
        LanguageModelProviderName::from("Fake Corp".to_string()),
    ));
    let subagent_model = provider.update_model("subagent-model", |model| {
        model.name = LanguageModelName::from("Subagent Model".to_string());
        model.supports_thinking = true;
    });
    let explicit_model = provider.update_model("explicit-model", |model| {
        model.name = LanguageModelName::from("Explicit Model".to_string());
    });

    cx.update(|cx| {
        LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
            registry.register_provider(provider, cx);
        });

        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.subagent_model = Some(LanguageModelSelection {
            provider: LanguageModelProviderSetting("fake-corp".to_string()),
            model: "subagent-model".to_string(),
            enable_thinking: true,
            effort: Some("high".to_string()),
            speed: None,
        });
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let parent_thread = cx.new(|cx| {
        Thread::new(
            project.clone(),
            project_context,
            context_server_registry,
            Templates::new(),
            Some(parent_model.clone()),
            cx,
        )
    });

    let subagent_thread = cx.new(|cx| Thread::new_subagent(&parent_thread, None, cx));
    let explicit_selection = LanguageModelSelection {
        provider: LanguageModelProviderSetting("fake-corp".to_string()),
        model: "explicit-model".to_string(),
        enable_thinking: false,
        effort: None,
        speed: None,
    };
    let explicit_subagent_thread =
        cx.new(|cx| Thread::new_subagent(&parent_thread, Some(&explicit_selection), cx));

    subagent_thread.read_with(cx, |subagent_thread, _cx| {
        assert_eq!(
            subagent_thread.model().map(|model| model.id()),
            Some(subagent_model.id())
        );
        assert!(subagent_thread.thinking_enabled());
        assert_eq!(subagent_thread.thinking_effort(), Some(&"high".to_string()));
    });

    explicit_subagent_thread.read_with(cx, |subagent_thread, _cx| {
        assert_eq!(
            subagent_thread.model().map(|model| model.id()),
            Some(explicit_model.id())
        );
        assert!(!subagent_thread.thinking_enabled());
        assert_eq!(subagent_thread.thinking_effort(), None);
    });

    parent_thread.update(cx, |parent_thread, _cx| {
        parent_thread.register_running_subagent(subagent_thread.downgrade());
        parent_thread.register_running_subagent(explicit_subagent_thread.downgrade());
    });
    parent_thread.update(cx, |parent_thread, cx| {
        parent_thread.set_model(parent_model.clone(), cx);
        parent_thread.set_thinking_enabled(false, cx);
        parent_thread.set_thinking_effort(None, cx);
    });

    subagent_thread.read_with(cx, |subagent_thread, _cx| {
        assert_eq!(
            subagent_thread.model().map(|model| model.id()),
            Some(subagent_model.id())
        );
        assert!(subagent_thread.thinking_enabled());
        assert_eq!(subagent_thread.thinking_effort(), Some(&"high".to_string()));
    });
    explicit_subagent_thread.read_with(cx, |subagent_thread, _cx| {
        assert_eq!(
            subagent_thread.model().map(|model| model.id()),
            Some(explicit_model.id())
        );
        assert!(!subagent_thread.thinking_enabled());
        assert_eq!(subagent_thread.thinking_effort(), None);
    });
}

#[gpui::test]
async fn test_max_subagent_depth_prevents_tool_registration(cx: &mut TestAppContext) {
    let fake = init_test(cx);

    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    let model = fake.model("fake");
    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));

    let deep_parent_thread = cx.new(|cx| {
        let mut thread = Thread::new(
            project.clone(),
            project_context,
            context_server_registry,
            Templates::new(),
            Some(model.clone()),
            cx,
        );
        thread.set_subagent_context(SubagentContext {
            parent_thread_id: acp_v2::SessionId::new("parent-id"),
            depth: MAX_SUBAGENT_DEPTH - 1,
            outcomes: Vec::new(),
        });
        thread
    });
    let deep_subagent_thread = cx.new(|cx| {
        let mut thread = Thread::new_subagent(&deep_parent_thread, None, cx);
        thread.add_default_tools(environment, cx);
        thread
    });

    deep_subagent_thread.read_with(cx, |thread, _| {
        assert_eq!(thread.depth(), MAX_SUBAGENT_DEPTH);
        assert!(
            !thread.has_registered_tool(SpawnAgentTool::NAME),
            "subagent tool should not be present at max depth"
        );
    });
}

#[gpui::test]
async fn test_lsp_tools_gated_by_feature_flag(cx: &mut TestAppContext) {
    let fake = init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    let model = fake.model("fake");
    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));

    let thread = cx.new(|cx| {
        let mut thread = Thread::new(
            project,
            project_context,
            context_server_registry,
            Templates::new(),
            Some(model.clone()),
            cx,
        );
        thread.add_default_tools(environment, cx);
        thread
    });

    let lsp_tool_names = [
        FindReferencesTool::NAME,
        GetCodeActionsTool::NAME,
        ApplyCodeActionTool::NAME,
        GoToDefinitionTool::NAME,
    ];

    // All LSP tools and the rename tool should be registered on the thread
    // regardless of the flag, since the feature flags only control exposure
    // to the model rather than registration.
    thread.read_with(cx, |thread, _| {
        for name in &lsp_tool_names {
            assert!(
                thread.has_registered_tool(name),
                "expected LSP tool {name} to be registered"
            );
        }
        assert!(
            thread.has_registered_tool(RenameTool::NAME),
            "expected rename tool to be registered"
        );
    });

    // Without the `lsp-tool` flag, sending a message should produce a
    // completion request whose tool list excludes the LSP tools.
    // The rename tool is on its own `rename-tool` flag with
    // `enabled_for_staff`, so it is already visible in debug builds.
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let tool_names = tool_names_for_completion(&completion);
    for name in &lsp_tool_names {
        assert!(
            !tool_names.iter().any(|t| t == name),
            "expected LSP tool {name} to be hidden without the lsp-tool flag, \
             but completion tools were: {tool_names:?}"
        );
    }
    assert!(
        tool_names.iter().any(|t| t == RenameTool::NAME),
        "expected rename tool to be visible (enabled_for_staff in debug builds), \
         but completion tools were: {tool_names:?}"
    );
    // Sanity check: a non-LSP default tool should still be exposed.
    assert!(
        tool_names.iter().any(|t| t == ReadFileTool::NAME),
        "expected non-LSP tools to still be exposed, got: {tool_names:?}"
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Enable the `lsp-tool` flag and send another message; the LSP tools
    // should now appear in the completion request.
    cx.update(|cx| {
        cx.update_flags(false, vec!["lsp-tool".to_string()]);
    });

    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["hello again"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let tool_names = tool_names_for_completion(&completion);
    for name in &lsp_tool_names {
        assert!(
            tool_names.iter().any(|t| t == name),
            "expected LSP tool {name} to be exposed when lsp-tool flag is on, \
             but completion tools were: {tool_names:?}"
        );
    }
    assert!(
        tool_names.iter().any(|t| t == RenameTool::NAME),
        "expected rename tool to still be exposed, \
         but completion tools were: {tool_names:?}"
    );
}

#[gpui::test]
async fn test_thread_tools_feature_gating(cx: &mut TestAppContext) {
    let fake = init_test(cx);

    // `CreateThreadToolFeatureFlag::enabled_for_staff()` returns true, which
    // means tests in debug builds resolve it to ON unless we explicitly
    // override it via `FeatureFlagsSettings`. Register the settings type and
    // install an (empty) `FeatureFlagStore` global so the `cx.has_flag` path
    // actually consults overrides instead of falling back to the
    // staff-debug-build default.
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, _| {
            store.register_setting::<feature_flags::FeatureFlagsSettings>();
        });
        cx.update_flags(false, vec![]);
    });

    fn set_flag_override(value: &str, cx: &mut TestAppContext) {
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content
                        .feature_flags
                        .get_or_insert_default()
                        .insert("create-thread-tool".to_string(), value.to_string());
                });
            });
        });
    }

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    let model = fake.model("fake");
    let environment = Rc::new(cx.update(|cx| {
        FakeThreadEnvironment::default().with_terminal(FakeTerminalHandle::new_never_exits(cx))
    }));

    let thread = cx.new(|cx| {
        let mut thread = Thread::new(
            project,
            project_context,
            context_server_registry,
            Templates::new(),
            Some(model.clone()),
            cx,
        );
        thread.add_default_tools(environment, cx);
        thread
    });

    // Both tools are registered regardless of feature state. Only creating a
    // sibling thread is gated; model discovery is also used by subagents.
    thread.read_with(cx, |thread, _| {
        assert!(thread.has_registered_tool(CreateThreadTool::NAME));
        assert!(thread.has_registered_tool(ListAgentsAndModelsTool::NAME));
    });

    // Flag explicitly off: model discovery remains available.
    set_flag_override("off", cx);
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["hello"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let tool_names = tool_names_for_completion(&completion);
    assert!(!tool_names.iter().any(|tool| tool == CreateThreadTool::NAME));
    assert!(
        tool_names
            .iter()
            .any(|tool| tool == ListAgentsAndModelsTool::NAME)
    );
    // Sanity check: an unrelated default tool should still be exposed.
    assert!(
        tool_names.iter().any(|t| t == ReadFileTool::NAME),
        "expected non-sibling-thread tools to still be exposed, got: {tool_names:?}"
    );
    fake.end_last(&model);
    cx.run_until_parked();

    // Flag explicitly on: the next completion request includes both tools.
    set_flag_override("on", cx);
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["hello again"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let tool_names = tool_names_for_completion(&completion);
    assert!(tool_names.iter().any(|tool| tool == CreateThreadTool::NAME));
    assert!(
        tool_names
            .iter()
            .any(|tool| tool == ListAgentsAndModelsTool::NAME)
    );
}

#[gpui::test]
async fn test_parent_cancel_stops_subagent(cx: &mut TestAppContext) {
    let fake = init_test(cx);

    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/test"), json!({})).await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let project_context = cx.new(|_cx| ProjectContext::default());
    let context_server_store = project.read_with(cx, |project, _| project.context_server_store());
    let context_server_registry =
        cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));
    let model = fake.model("fake");

    let parent = cx.new(|cx| {
        Thread::new(
            project.clone(),
            project_context.clone(),
            context_server_registry.clone(),
            Templates::new(),
            Some(model.clone()),
            cx,
        )
    });

    let subagent = cx.new(|cx| Thread::new_subagent(&parent, None, cx));

    parent.update(cx, |thread, _cx| {
        thread.register_running_subagent(subagent.downgrade());
    });

    subagent
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Do work".to_string()], cx)
        })
        .unwrap();
    cx.run_until_parked();

    subagent.read_with(cx, |thread, _| {
        assert!(!thread.is_turn_complete(), "subagent should be running");
    });

    parent.update(cx, |thread, cx| {
        thread.cancel(cx).detach();
    });

    subagent.read_with(cx, |thread, _| {
        assert!(
            thread.is_turn_complete(),
            "subagent should be cancelled when parent cancels"
        );
    });
}

#[gpui::test]
async fn test_subagent_auto_compaction(cx: &mut TestAppContext) {
    let test = SubagentCompactionTest::new(cx).await;
    let send = test.send("subagent task prompt", cx);
    test.tool_round(900_000, cx);

    let request = test.compaction_request();
    assert_eq!(request.thread_id, Some(test.handle.id().to_string()));
    assert_eq!(
        request.messages.last().unwrap().string_contents(),
        COMPACTION_PROMPT
    );
    assert_eq!(
        request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                MessageContent::ToolResult(result) => Some(result.text_contents()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec!["tool output"],
    );
    test.fail_compaction(
        http_client::StatusCode::SERVICE_UNAVAILABLE,
        Some(Duration::from_secs(3)),
        cx,
    );
    test.assert_running(cx);
    assert_eq!(test.fake.pending_completions(), Vec::new());
    cx.executor()
        .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
            3,
        )));
    cx.run_until_parked();
    let retry_request = test.compaction_request();
    assert_eq!(retry_request.messages, request.messages);
    let request = retry_request;

    test.fake
        .send_text(&test.model, &request, "subagent summary");
    test.fake.end_stream(&test.model, &request);
    cx.run_until_parked();

    let request = test.fake.pending_completions().pop().unwrap();
    assert_eq!(request.intent, Some(CompletionIntent::ToolResults));
    assert_eq!(request.thread_id, Some(test.handle.id().to_string()));
    assert_eq!(
        request
            .messages
            .iter()
            .filter(|message| message.role != Role::System)
            .map(|message| message.string_contents())
            .collect::<Vec<_>>(),
        vec![
            "subagent task prompt",
            "The previous conversation was compacted. Use this summary as context:\n\nsubagent summary",
        ],
    );
    test.fake
        .send_text(&test.model, &request, "subagent answer");
    test.fake.end_stream(&test.model, &request);
    assert_eq!(send.await.unwrap(), "subagent answer");
    test.assert_stopped(cx);

    let handle = cx
        .update(|cx| {
            test.environment
                .resume_subagent_thread(test.handle.id(), cx)
        })
        .unwrap();
    assert_eq!(handle.id(), test.handle.id());
    let send = cx.update(|cx| handle.send("follow-up task".to_string(), &cx.to_async()));
    cx.run_until_parked();
    let request = test.fake.pending_completions().pop().unwrap();
    assert_eq!(request.intent, Some(CompletionIntent::Subagent));
    assert_eq!(
        request.messages.last().unwrap().string_contents(),
        "follow-up task"
    );
    test.fake
        .send_text(&test.model, &request, "follow-up answer");
    test.fake.end_stream(&test.model, &request);
    assert_eq!(send.await.unwrap(), "follow-up answer");
    test.assert_stopped(cx);

    for use_tool in [false, true] {
        let send = test.send("refused follow-up", cx);
        if use_tool {
            test.tool_round(0, cx);
        }
        test.fake.send_last_event(
            &test.model,
            LanguageModelCompletionEvent::Stop(StopReason::Refusal(None)),
        );
        test.fake.end_last(&test.model);
        assert_eq!(
            send.await.unwrap_err().to_string(),
            "The agent refused to process that prompt. Try again."
        );
        test.assert_stopped(cx);
    }
}

#[gpui::test]
async fn test_subagent_compaction_respects_settings_and_context_window(cx: &mut TestAppContext) {
    for (enabled, max_tokens, max_output_tokens, input_tokens) in [
        (true, 1_000_000, None, 899_999),
        (false, 1_000_000, None, 799_999),
        (true, 79_999, None, 63_999),
        (true, 100_000, Some(20_001), 79_999),
    ] {
        let test = SubagentCompactionTest::new(cx).await;
        test.configure_compaction(enabled, max_tokens, max_output_tokens, cx);
        let send = test.send("subagent task prompt", cx);
        test.tool_round(input_tokens, cx);
        let request = test.fake.pending_completions().pop().unwrap();
        assert_eq!(request.intent, Some(CompletionIntent::ToolResults));
        test.assert_running(cx);
        test.fake
            .send_text(&test.model, &request, "subagent answer");
        test.fake.end_stream(&test.model, &request);
        assert_eq!(send.await.unwrap(), "subagent answer");
        test.assert_stopped(cx);
    }
}

#[gpui::test]
async fn test_subagent_context_limit_warning_when_compaction_unavailable(cx: &mut TestAppContext) {
    for (enabled, max_tokens, max_output_tokens, warning_tokens) in [
        (false, 1_000_000, None, 800_000),
        (true, 79_999, None, 64_000),
        (true, 100_000, Some(20_001), 80_000),
    ] {
        let test = SubagentCompactionTest::new(cx).await;
        test.configure_compaction(enabled, max_tokens, max_output_tokens, cx);
        let send = test.send("subagent task prompt", cx);
        let request = test.fake.pending_completions().pop().unwrap();
        test.fake.send_text(&test.model, &request, "partial work");
        test.update_usage(warning_tokens - 1, cx);
        test.assert_running(cx);
        assert!(!test.fake.is_stream_closed(&test.model, &request));
        test.update_usage(warning_tokens, cx);
        assert_eq!(
            send.await.unwrap_err().to_string(),
            format!(
                "{SUBAGENT_CONTEXT_LIMIT_WARNING}\n\nPartial subagent output (last 3 messages, up to 4096 characters each):\n\npartial work"
            ),
        );
        test.assert_stopped(cx);
        assert!(test.fake.is_stream_closed(&test.model, &request));
        test.fake.end_stream(&test.model, &request);
        assert_eq!(test.fake.pending_completions(), Vec::new());
        test.assert_no_compaction(cx).await;

        let send = test.send("wrap up", cx);
        let request = test.fake.pending_completions().pop().unwrap();
        test.fake.send_text(&test.model, &request, "wrapped up");
        test.update_usage(warning_tokens + 1, cx);
        test.assert_running(cx);
        test.fake.end_stream(&test.model, &request);
        assert_eq!(send.await.unwrap(), "wrapped up");
        test.assert_stopped(cx);
    }
}

#[gpui::test]
async fn test_subagent_context_limit_exceeded_without_partial_output(cx: &mut TestAppContext) {
    let test = SubagentCompactionTest::new(cx).await;
    test.configure_compaction(false, 1_000_000, None, cx);
    let send = test.send("subagent task prompt", cx);
    let request = test.fake.pending_completions().pop().unwrap();
    test.update_usage(1_000_000, cx);
    assert_eq!(
        send.await.unwrap_err().to_string(),
        SUBAGENT_CONTEXT_LIMIT_WARNING,
    );
    test.assert_stopped(cx);
    assert!(test.fake.is_stream_closed(&test.model, &request));
    test.fake.end_stream(&test.model, &request);
    assert_eq!(test.fake.pending_completions(), Vec::new());
}

#[gpui::test]
async fn test_native_subagent_reports_and_restores_each_runs_outcome(cx: &mut TestAppContext) {
    let test = SubagentCompactionTest::new(cx).await;
    test.configure_compaction(false, 1_000_000, None, cx);
    let session_id = test.handle.id();
    let subagent = test._agent.read_with(cx, |agent, _| {
        agent.sessions[&session_id].acp_thread.upgrade().unwrap()
    });
    subagent.read_with(cx, |subagent, _| {
        let association = subagent
            .subagent_association()
            .expect("a native subagent has an association");
        assert_eq!(association.title.as_deref(), Some("subagent"));
        assert!(association.can_cancel);
    });

    let send = test.send("first task", cx);
    let request = test.fake.pending_completions().pop().unwrap();
    test.fake.send_text(&test.model, &request, "done");
    test.fake.end_stream(&test.model, &request);
    assert_eq!(send.await.unwrap(), "done");
    let first_run_end = subagent.read_with(cx, |subagent, _| subagent.entries().len());

    // The run itself stops as cancelled, but its tool call reports a failure.
    let send = test.send("second task", cx);
    let request = test.fake.pending_completions().pop().unwrap();
    test.update_usage(1_000_000, cx);
    let error = send.await.unwrap_err().to_string();
    test.fake.end_stream(&test.model, &request);
    cx.run_until_parked();
    let second_run_end = subagent.read_with(cx, |subagent, _| subagent.entries().len());

    let mut failure = acp_v2::Error::internal_error();
    failure.message = error;
    let idle = |stop_reason: acp_v2::StopReason| {
        acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new().stop_reason(stop_reason))
    };
    let expected = vec![
        SubagentOutcome {
            entry_count: first_run_end,
            stop_reason: acp_v2::StopReason::EndTurn,
        },
        SubagentOutcome {
            entry_count: second_run_end,
            stop_reason: acp_v2::StopReason::Error(acp_v2::ErrorStopReason::new().error(failure)),
        },
    ];
    let assert_reported = |subagent: &Entity<AcpThread>, cx: &mut TestAppContext| {
        subagent.read_with(cx, |subagent, _| {
            for (entry_ix, outcome) in [(0, &expected[0]), (first_run_end, &expected[1])] {
                assert_eq!(
                    subagent.subagent_outcome_after(entry_ix),
                    Some(&idle(outcome.stop_reason.clone())),
                    "the run starting at {entry_ix}"
                );
            }
            assert_eq!(
                subagent.foreground_state(),
                Some(&idle(expected[1].stop_reason.clone()))
            );
        });
    };
    test.thread.read_with(cx, |thread, _| {
        assert_eq!(thread.subagent_outcomes(), expected.as_slice())
    });
    assert_reported(&subagent, cx);

    let project = test
        .thread
        .read_with(cx, |thread, _| thread.project.clone());
    let SubagentCompactionTest {
        _agent: agent,
        _acp_thread,
        parent,
        thread,
        environment,
        handle,
        ..
    } = test;
    drop((_acp_thread, parent, thread, environment, handle, subagent));
    cx.run_until_parked();
    release_dropped_entities(cx);
    agent.read_with(cx, |agent, _| assert!(agent.sessions.is_empty()));

    let reloaded = agent
        .update(cx, |agent, cx| agent.open_thread(session_id, project, cx))
        .await
        .unwrap();
    reloaded.read_with(cx, |subagent, _| {
        assert_eq!(subagent.entries().len(), second_run_end);
        assert!(subagent.subagent_association().is_some());
    });
    assert_reported(&reloaded, cx);
}

#[gpui::test]
async fn test_native_subagent_restores_the_outcome_of_a_retry_from_its_own_view(
    cx: &mut TestAppContext,
) {
    let test = SubagentCompactionTest::new(cx).await;
    test.configure_compaction(false, 1_000_000, None, cx);
    let session_id = test.handle.id();
    let subagent = test._agent.read_with(cx, |agent, _| {
        agent.sessions[&session_id].acp_thread.upgrade().unwrap()
    });

    let send = test.send("task", cx);
    test.fake.send_last_error(
        &test.model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("test"),
            http_client::StatusCode::BAD_REQUEST,
            "request failed".to_string(),
            None,
        ),
    );
    test.fake.end_last(&test.model);
    let error = send.await.unwrap_err().to_string();
    let failed_run_end = subagent.read_with(cx, |subagent, _| subagent.entries().len());

    // A retry from the subagent's own view doesn't go through the parent's tool call.
    let retry = subagent.update(cx, |subagent, cx| subagent.retry(cx));
    cx.run_until_parked();
    test.fake.send_last_text(&test.model, "done");
    test.fake.end_last(&test.model);
    cx.run_until_parked();
    retry.await.unwrap();
    let run_end = subagent.read_with(cx, |subagent, _| subagent.entries().len() - 1);

    let mut failure = acp_v2::Error::internal_error();
    failure.message = error;
    test.thread.read_with(cx, |thread, _| {
        assert_eq!(
            thread.subagent_outcomes(),
            [
                SubagentOutcome {
                    entry_count: failed_run_end,
                    stop_reason: acp_v2::StopReason::Error(
                        acp_v2::ErrorStopReason::new().error(failure)
                    ),
                },
                SubagentOutcome {
                    entry_count: run_end + 1,
                    stop_reason: acp_v2::StopReason::EndTurn,
                },
            ]
        )
    });

    let done = acp_v2::StateUpdate::Idle(
        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::EndTurn),
    );
    let assert_done = |subagent: &Entity<AcpThread>, cx: &mut TestAppContext| {
        subagent.read_with(cx, |subagent, _| {
            assert_eq!(subagent.subagent_outcome_between(0, run_end), Some(&done));
        });
    };
    assert_done(&subagent, cx);

    let project = test
        .thread
        .read_with(cx, |thread, _| thread.project.clone());
    let SubagentCompactionTest {
        _agent: agent,
        _acp_thread,
        parent,
        thread,
        environment,
        handle,
        ..
    } = test;
    drop((_acp_thread, parent, thread, environment, handle, subagent));
    cx.run_until_parked();
    release_dropped_entities(cx);
    agent.read_with(cx, |agent, _| assert!(agent.sessions.is_empty()));

    let reloaded = agent
        .update(cx, |agent, cx| agent.open_thread(session_id, project, cx))
        .await
        .unwrap();
    assert_done(&reloaded, cx);
}

#[gpui::test]
async fn test_subagent_context_limit_preserves_result_after_turn_completes(
    cx: &mut TestAppContext,
) {
    for provider_error in [false, true] {
        let test = SubagentCompactionTest::new(cx).await;
        test.configure_compaction(false, 1_000_000, None, cx);
        let send = test.send("subagent task prompt", cx);
        test.fake.send_last_text(&test.model, "partial work");
        // The final usage update crosses the limit as the turn ends, so the limit
        // signal fires while the finished turn's result is still on its way.
        test.fake.send_last_event(
            &test.model,
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: 800_000,
                ..TokenUsage::default()
            }),
        );
        if provider_error {
            test.fake.send_last_error(
                &test.model,
                LanguageModelCompletionError::from_http_status(
                    LanguageModelProviderName::new("test"),
                    http_client::StatusCode::BAD_REQUEST,
                    "terminal provider error".to_string(),
                    None,
                ),
            );
        }
        test.fake.end_last(&test.model);

        if provider_error {
            assert_eq!(
                send.await.unwrap_err().to_string(),
                concat!(
                    "terminal provider error\n\n",
                    "Partial subagent output (last 3 messages, up to 4096 characters each):\n\n",
                    "partial work",
                ),
            );
        } else {
            assert_eq!(send.await.unwrap(), "partial work");
        }
        test.assert_stopped(cx);
        assert_eq!(test.fake.pending_completions(), Vec::new());
    }
}

#[gpui::test]
async fn test_subagent_compaction_exhausts_transient_retries(cx: &mut TestAppContext) {
    let test = SubagentCompactionTest::new(cx).await;
    let send = test.send("subagent task prompt", cx);
    test.tool_round(950_000, cx);
    for request_index in 0..5 {
        test.fail_compaction(
            http_client::StatusCode::SERVICE_UNAVAILABLE,
            Some(Duration::from_secs(3)),
            cx,
        );
        assert_eq!(test.fake.pending_completions(), Vec::new());
        if request_index < 4 {
            test.assert_running(cx);
            cx.executor()
                .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
                    3,
                )));
            cx.run_until_parked();
        }
    }
    assert_eq!(
        send.await.unwrap_err().to_string(),
        concat!(
            "Automatic context compaction failed: compaction provider error\n\n",
            "Partial subagent output (last 3 messages, up to 4096 characters each):\n\n",
            "partial work",
        ),
    );
    test.assert_stopped(cx);
    test.assert_no_compaction(cx).await;
    cx.executor()
        .advance_clock(crate::maximum_retry_delay_with_jitter(Duration::from_secs(
            3,
        )));
    cx.run_until_parked();
    assert_eq!(test.fake.pending_completions(), Vec::new());
}

#[gpui::test]
async fn test_subagent_parent_cancellation_before_acceptance(cx: &mut TestAppContext) {
    let test = SubagentCompactionTest::new(cx).await;
    let send = cx.update(|cx| {
        test.handle
            .send("subagent task prompt".into(), &cx.to_async())
    });
    while test
        .parent
        .read_with(cx, |thread, cx| thread.running_subagent_ids(cx).is_empty())
    {
        assert!(cx.executor().tick(), "subagent registers with its parent");
    }
    assert!(
        test.thread
            .read_with(cx, |thread, _| thread.last_user_message_id().is_none())
    );
    test.parent.update(cx, |thread, cx| thread.cancel(cx)).await;
    cx.run_until_parked();
    assert!(
        test.fake.pending_completions().is_empty(),
        "cancelled child must not start a provider request"
    );
    assert_eq!(send.await.unwrap_err().to_string(), "User canceled");
    test.assert_stopped(cx);
}

#[gpui::test]
async fn test_subagent_compaction_parent_cancellation(cx: &mut TestAppContext) {
    let test = SubagentCompactionTest::new(cx).await;
    let send = test.send("subagent task prompt", cx);
    test.tool_round(950_000, cx);
    let request = test.compaction_request();
    test.fake
        .send_text(&test.model, &request, "partial summary");
    cx.run_until_parked();
    assert!(!test.fake.is_stream_closed(&test.model, &request));
    test.parent.update(cx, |thread, cx| thread.cancel(cx)).await;
    assert_eq!(send.await.unwrap_err().to_string(), "User canceled");
    cx.run_until_parked();
    assert!(test.fake.is_stream_closed(&test.model, &request));
    test.assert_stopped(cx);
    test.assert_no_compaction(cx).await;
    test.fake.end_stream(&test.model, &request);
    cx.run_until_parked();
    assert_eq!(test.fake.pending_completions(), Vec::new());
}

#[gpui::test]
async fn test_subagent_compaction_error_propagation(cx: &mut TestAppContext) {
    for provider_error in [false, true] {
        let test = SubagentCompactionTest::new(cx).await;
        let send = test.send("subagent task prompt", cx);
        test.tool_round(950_000, cx);
        let error = if provider_error {
            test.fail_compaction(http_client::StatusCode::BAD_REQUEST, None, cx);
            "compaction provider error"
        } else {
            test.fake
                .end_stream(&test.model, &test.compaction_request());
            "Compaction produced an empty summary"
        };
        assert_eq!(
            send.await.unwrap_err().to_string(),
            format!(
                "Automatic context compaction failed: {error}\n\n\
                 Partial subagent output (last 3 messages, up to 4096 characters each):\n\n\
                 partial work"
            )
        );
        test.assert_stopped(cx);
        test.assert_no_compaction(cx).await;
        assert_eq!(test.fake.pending_completions(), Vec::new());
    }
}

#[gpui::test]
async fn test_subagent_error_propagation(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.auto_compact.enabled = false;
        AgentSettings::override_global(settings, cx);
    });
    cx.update(|cx| {
        cx.update_flags(true, vec!["subagents".to_string()]);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "a": {
                "b.md": "Lorem"
            }
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let acp_thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
        })
        .await
        .unwrap();
    let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
    let thread = agent.read_with(cx, |agent, _| {
        agent.sessions.get(&session_id).unwrap().thread.clone()
    });
    let model = fake.model("thread");

    thread.update(cx, |thread, cx| {
        thread.set_model(model.clone(), cx);
    });
    cx.run_until_parked();

    // Start the parent turn
    let send = cx.update(|cx| {
        connection.send_and_wait_for_completion(acp_thread.clone(), vec!["Prompt".into()], cx)
    });
    cx.run_until_parked();
    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "spawning subagent");
    let subagent_tool_input = SpawnAgentToolInput {
        label: "label".to_string(),
        message: "subagent task prompt".to_string(),
        session_id: None,
        model: None,
        run_in_background: false,
    };
    let subagent_tool_use = LanguageModelToolUse {
        id: "subagent_1".into(),
        name: SpawnAgentTool::NAME.into(),
        raw_input: serde_json::to_string(&subagent_tool_input).unwrap(),
        input: language_model::LanguageModelToolUseInput::Json(
            serde_json::to_value(&subagent_tool_input).unwrap(),
        ),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_event(
        &model,
        &request,
        LanguageModelCompletionEvent::ToolUse(subagent_tool_use),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    let subagent_session_id = thread.read_with(cx, |thread, cx| {
        let subagent_ids = thread.running_subagent_ids(cx);
        assert_eq!(subagent_ids.len(), 1);
        subagent_ids.into_iter().next().unwrap()
    });

    let request = fake.pending_completions_for(&model).pop().unwrap();
    fake.send_text(&model, &request, "partial work");
    fake.send_error(
        &model,
        &request,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("test"),
            http_client::StatusCode::PAYLOAD_TOO_LARGE,
            "prompt too large".to_string(),
            None,
        ),
    );
    fake.end_stream(&model, &request);

    cx.run_until_parked();

    thread.read_with(cx, |thread, cx| {
        assert_eq!(
            thread.running_subagent_ids(cx),
            Vec::new(),
            "The subagent should no longer be running"
        );
    });

    let request = fake.pending_completions_for(&model).pop().unwrap();
    assert_eq!(request.intent, Some(CompletionIntent::ToolResults));
    let tool_results = request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            MessageContent::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_results.len(), 1);
    let tool_result = tool_results.first().unwrap();
    assert_eq!(tool_result.tool_use_id.to_string(), "subagent_1");
    assert_eq!(&*tool_result.tool_name, SpawnAgentTool::NAME);
    assert!(tool_result.is_error);
    assert_eq!(
        tool_result.text_contents(),
        json!({
            "session_id": subagent_session_id,
            "error": concat!(
                "prompt too large\n\n",
                "Partial subagent output (last 3 messages, up to 4096 characters each):\n\n",
                "partial work",
            ),
        })
        .to_string(),
    );
    fake.send_text(&model, &request, "Response after error");
    fake.end_stream(&model, &request);

    send.await.unwrap();
}

#[gpui::test]
async fn test_edit_file_tool_deny_rule_blocks_edit(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root", json!({"sensitive_config.txt": "secret data"}))
        .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            EditFileTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![agent_settings::CompiledRegex::new(r"sensitive", false).unwrap()],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let context_server_registry =
        cx.new(|cx| crate::ContextServerRegistry::new(project.read(cx).context_server_store(), cx));
    let language_registry = project.read_with(cx, |project, _cx| project.languages().clone());
    let templates = crate::Templates::new();
    let thread = cx.new(|cx| {
        crate::Thread::new(
            project.clone(),
            cx.new(|_cx| prompt_store::ProjectContext::default()),
            context_server_registry,
            templates.clone(),
            None,
            cx,
        )
    });
    let action_log = cx.update(|cx| thread.read(cx).action_log.clone());

    let tool = Arc::new(crate::EditFileTool::new(
        project.clone(),
        thread.downgrade(),
        action_log,
        language_registry,
    ));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::EditFileToolInput {
                path: "root/sensitive_config.txt".into(),
                edits: vec![],
            }),
            event_stream,
            cx,
        )
    });

    let result = task.await;
    assert!(result.is_err(), "expected edit to be blocked");
    assert!(
        result.unwrap_err().to_string().contains("blocked"),
        "error should mention the edit was blocked"
    );
}

#[gpui::test]
async fn test_delete_path_tool_deny_rule_blocks_deletion(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root", json!({"important_data.txt": "critical info"}))
        .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            DeletePathTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![agent_settings::CompiledRegex::new(r"important", false).unwrap()],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let action_log = cx.new(|_cx| action_log::ActionLog::new(project.clone()));

    let tool = Arc::new(crate::DeletePathTool::new(project, action_log));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::DeletePathToolInput {
                path: "root/important_data.txt".to_string(),
            }),
            event_stream,
            cx,
        )
    });

    let result = task.await;
    assert!(result.is_err(), "expected deletion to be blocked");
    assert!(
        result.unwrap_err().contains("blocked"),
        "error should mention the deletion was blocked"
    );
}

#[gpui::test]
async fn test_move_path_tool_denies_if_destination_denied(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/root",
        json!({
            "safe.txt": "content",
            "protected": {}
        }),
    )
    .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            MovePathTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![agent_settings::CompiledRegex::new(r"protected", false).unwrap()],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let tool = Arc::new(crate::MovePathTool::new(project));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::MovePathToolInput {
                source_path: "root/safe.txt".to_string(),
                destination_path: "root/protected/safe.txt".to_string(),
            }),
            event_stream,
            cx,
        )
    });

    let result = task.await;
    assert!(
        result.is_err(),
        "expected move to be blocked due to destination path"
    );
    assert!(
        result.unwrap_err().contains("blocked"),
        "error should mention the move was blocked"
    );
}

#[gpui::test]
async fn test_move_path_tool_denies_if_source_denied(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/root",
        json!({
            "secret.txt": "secret content",
            "public": {}
        }),
    )
    .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            MovePathTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![agent_settings::CompiledRegex::new(r"secret", false).unwrap()],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let tool = Arc::new(crate::MovePathTool::new(project));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::MovePathToolInput {
                source_path: "root/secret.txt".to_string(),
                destination_path: "root/public/not_secret.txt".to_string(),
            }),
            event_stream,
            cx,
        )
    });

    let result = task.await;
    assert!(
        result.is_err(),
        "expected move to be blocked due to source path"
    );
    assert!(
        result.unwrap_err().contains("blocked"),
        "error should mention the move was blocked"
    );
}

#[gpui::test]
async fn test_copy_path_tool_deny_rule_blocks_copy(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/root",
        json!({
            "confidential.txt": "confidential data",
            "dest": {}
        }),
    )
    .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            CopyPathTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![
                    agent_settings::CompiledRegex::new(r"confidential", false).unwrap(),
                ],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let tool = Arc::new(crate::CopyPathTool::new(project));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::CopyPathToolInput {
                source_path: "root/confidential.txt".to_string(),
                destination_path: "root/dest/copy.txt".to_string(),
            }),
            event_stream,
            cx,
        )
    });

    let result = task.await;
    assert!(result.is_err(), "expected copy to be blocked");
    assert!(
        result.unwrap_err().contains("blocked"),
        "error should mention the copy was blocked"
    );
}

#[gpui::test]
async fn test_web_search_tool_deny_rule_blocks_search(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            WebSearchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![
                    agent_settings::CompiledRegex::new(r"internal\.company", false).unwrap(),
                ],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let tool = Arc::new(crate::WebSearchTool);
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let input: crate::WebSearchToolInput =
        serde_json::from_value(json!({"query": "internal.company.com secrets"})).unwrap();

    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    let result = task.await;
    assert!(result.is_err(), "expected search to be blocked");
    match result.unwrap_err() {
        crate::WebSearchToolOutput::Error { error } => {
            assert!(
                error.contains("blocked"),
                "error should mention the search was blocked"
            );
        }
        other => panic!("expected Error variant, got: {other:?}"),
    }
}

#[gpui::test]
async fn test_edit_file_tool_allow_rule_skips_confirmation(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root", json!({"README.md": "# Hello"}))
        .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            EditFileTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Confirm),
                always_allow: vec![agent_settings::CompiledRegex::new(r"\.md$", false).unwrap()],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let context_server_registry =
        cx.new(|cx| crate::ContextServerRegistry::new(project.read(cx).context_server_store(), cx));
    let language_registry = project.read_with(cx, |project, _cx| project.languages().clone());
    let templates = crate::Templates::new();
    let thread = cx.new(|cx| {
        crate::Thread::new(
            project.clone(),
            cx.new(|_cx| prompt_store::ProjectContext::default()),
            context_server_registry,
            templates.clone(),
            None,
            cx,
        )
    });
    let action_log = thread.read_with(cx, |thread, _cx| thread.action_log().clone());

    let tool = Arc::new(crate::EditFileTool::new(
        project,
        thread.downgrade(),
        action_log,
        language_registry,
    ));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let _task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::EditFileToolInput {
                path: "root/README.md".into(),
                edits: vec![],
            }),
            event_stream,
            cx,
        )
    });

    cx.run_until_parked();

    let event = rx.try_recv();
    assert!(
        !matches!(event, Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))),
        "expected no authorization request for allowed .md file"
    );
}

#[gpui::test]
async fn test_edit_file_tool_allow_still_prompts_for_local_settings(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/root",
        json!({
            ".zed": {
                "settings.json": "{}"
            },
            "README.md": "# Hello"
        }),
    )
    .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let context_server_registry =
        cx.new(|cx| crate::ContextServerRegistry::new(project.read(cx).context_server_store(), cx));
    let language_registry = project.read_with(cx, |project, _cx| project.languages().clone());
    let templates = crate::Templates::new();
    let thread = cx.new(|cx| {
        crate::Thread::new(
            project.clone(),
            cx.new(|_cx| prompt_store::ProjectContext::default()),
            context_server_registry,
            templates.clone(),
            None,
            cx,
        )
    });
    let action_log = thread.read_with(cx, |thread, _cx| thread.action_log().clone());

    let tool = Arc::new(crate::EditFileTool::new(
        project,
        thread.downgrade(),
        action_log,
        language_registry,
    ));

    // Editing a file inside .zed/ should still prompt even with global default: allow,
    // because local settings paths are sensitive and require confirmation regardless.
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();
    let _task = cx.update(|cx| {
        tool.run(
            ToolInput::resolved(crate::EditFileToolInput {
                path: "root/.zed/settings.json".into(),
                edits: vec![],
            }),
            event_stream,
            cx,
        )
    });

    let _update = rx.expect_update_fields().await;
    let _auth = rx.expect_authorization().await;
}

#[gpui::test]
async fn test_fetch_tool_deny_rule_blocks_url(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![
                    agent_settings::CompiledRegex::new(r"internal\.company\.com", false).unwrap(),
                ],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::with_200_response();

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://internal.company.com/api"})).unwrap();

    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    let result = task.await;
    assert!(result.is_err(), "expected fetch to be blocked");
    assert!(
        result.unwrap_err().contains("blocked"),
        "error should mention the fetch was blocked"
    );
}

#[gpui::test]
async fn test_fetch_tool_allow_rule_skips_confirmation(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Confirm),
                always_allow: vec![agent_settings::CompiledRegex::new(r"docs\.rs", false).unwrap()],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        // The fetch tool also gates on the shared per-host network grant, so
        // grant docs.rs to keep this URL fully silent.
        settings
            .sandbox_permissions
            .network_hosts
            .push("docs.rs".into());
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::with_200_response();

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://docs.rs/some-crate"})).unwrap();

    let _task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    cx.run_until_parked();

    let event = rx.try_recv();
    assert!(
        !matches!(event, Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))),
        "expected no authorization request for allowed and granted docs.rs URL"
    );
}

/// A fetch to a host that hasn't been granted network access prompts for the
/// shared per-host sandbox grant, even when the tool itself is allowed.
#[gpui::test]
async fn test_fetch_tool_prompts_for_ungranted_host(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::with_200_response();

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://example.com/page"})).unwrap();

    let _task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    cx.run_until_parked();

    let authorization = rx.expect_authorization().await;
    let details = acp_thread::sandbox_authorization_details_from_meta(
        &authorization.tool_call.meta.value().cloned(),
    )
    .expect("an ungranted host should request a sandbox network grant");
    assert_eq!(details.network_hosts, vec!["example.com".to_string()]);
    assert!(!details.network_all_hosts);
}

/// A host already present in the shared sandbox grants lets a fetch proceed
/// without any prompt — the same grant the terminal tool records and consults.
#[gpui::test]
async fn test_fetch_tool_granted_host_skips_prompt(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        // Allow the tool itself so only the shared per-host grant is under test.
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        settings
            .sandbox_permissions
            .network_hosts
            .push("example.com".into());
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::with_200_response();

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://example.com/page"})).unwrap();

    let _task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    cx.run_until_parked();

    let event = rx.try_recv();
    assert!(
        !matches!(event, Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))),
        "expected no authorization request for an already-granted host"
    );
}

/// Loopback / IP-literal hosts can't be granted individually, so without
/// unsandboxed access a fetch to them is refused with guidance to grant it.
#[gpui::test]
async fn test_fetch_tool_refuses_loopback_without_unsandboxed(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        // Allow the tool itself so the request reaches the per-host gate.
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::with_200_response();

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "http://localhost:3000/api"})).unwrap();

    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
    let result = task.await;
    assert!(result.is_err(), "expected a loopback fetch to be refused");
    assert!(
        result.unwrap_err().contains("unsandboxed"),
        "error should point at unsandboxed access as the way to reach loopback hosts"
    );
}

/// Granting unsandboxed access lifts every fetch restriction, matching the
/// terminal: even loopback hosts become reachable and no per-host prompt is
/// requested.
#[gpui::test]
async fn test_fetch_tool_unsandboxed_lifts_restrictions(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.sandbox_permissions.allow_unsandboxed = true;
        // Allow the tool itself so only the per-host gate is under test.
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::with_200_response();

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    // A loopback host that could never be granted individually is reachable,
    // and no per-host authorization is requested.
    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "http://localhost:3000/api"})).unwrap();

    let _task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    cx.run_until_parked();

    let event = rx.try_recv();
    assert!(
        !matches!(event, Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))),
        "expected no authorization request when unsandboxed access is granted"
    );
}

/// A granted host that redirects to a loopback target must not have that
/// redirect followed: loopback hosts can't be granted individually, so the hop
/// is refused just like a direct loopback fetch. This is the redirect variant of
/// the SSRF protection — the approved domain can't be used to bounce the request
/// onto the local machine.
#[gpui::test]
async fn test_fetch_tool_refuses_redirect_to_loopback(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        settings
            .sandbox_permissions
            .network_hosts
            .push("example.com".into());
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::create(|req| async move {
        let uri = req.uri().to_string();
        assert!(
            uri.contains("example.com"),
            "the loopback redirect target must never be requested, but saw {uri}"
        );
        Ok(gpui::http_client::Response::builder()
            .status(302)
            .header("location", "http://localhost:3000/internal")
            .body("".into())
            .unwrap())
    });

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, _rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://example.com/start"})).unwrap();

    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
    let result = task.await;
    assert!(
        result.is_err(),
        "expected a redirect to a loopback host to be refused"
    );
    assert!(
        result.unwrap_err().contains("unsandboxed"),
        "error should point at unsandboxed access as the way to reach loopback hosts"
    );
}

/// A granted host that redirects to a *different*, ungranted host triggers a
/// fresh per-host authorization prompt for the redirect target — the redirect is
/// not silently followed to a host the user never approved.
#[gpui::test]
async fn test_fetch_tool_reauthorizes_redirect_to_new_host(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        settings
            .sandbox_permissions
            .network_hosts
            .push("example.com".into());
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::create(|req| async move {
        let uri = req.uri().to_string();
        assert!(
            uri.contains("example.com"),
            "the ungranted redirect target must not be requested before authorization, \
             but saw {uri}"
        );
        Ok(gpui::http_client::Response::builder()
            .status(302)
            .header("location", "https://redirect-target.example/landing")
            .body("".into())
            .unwrap())
    });

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://example.com/start"})).unwrap();

    let _task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

    cx.run_until_parked();

    let authorization = rx.expect_authorization().await;
    let details = acp_thread::sandbox_authorization_details_from_meta(
        &authorization.tool_call.meta.value().cloned(),
    )
    .expect("a redirect to an ungranted host should request a sandbox network grant");
    assert_eq!(
        details.network_hosts,
        vec!["redirect-target.example".to_string()]
    );
    assert!(!details.network_all_hosts);
}

/// Redirects between paths on an already-granted host are followed without any
/// additional prompt, so ordinary redirects (http→https upgrades, trailing-slash
/// canonicalization, etc.) keep working after the per-hop authorization change.
#[gpui::test]
async fn test_fetch_tool_follows_same_host_redirect(cx: &mut TestAppContext) {
    init_test(cx);

    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            FetchTool::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        settings
            .sandbox_permissions
            .network_hosts
            .push("example.com".into());
        agent_settings::AgentSettings::override_global(settings, cx);
    });

    let http_client = gpui::http_client::FakeHttpClient::create(|req| async move {
        let uri = req.uri().to_string();
        if uri.ends_with("/start") {
            Ok(gpui::http_client::Response::builder()
                .status(302)
                .header("location", "https://example.com/final")
                .body("".into())
                .unwrap())
        } else if uri.ends_with("/final") {
            Ok(gpui::http_client::Response::builder()
                .status(200)
                .header("content-type", "text/plain")
                .body("final content".into())
                .unwrap())
        } else {
            panic!("unexpected request to {uri}");
        }
    });

    let tool = Arc::new(crate::FetchTool::new(http_client));
    let (event_stream, mut rx) = crate::ToolCallEventStream::test();

    let input: crate::FetchToolInput =
        serde_json::from_value(json!({"url": "https://example.com/start"})).unwrap();

    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
    let result = task.await;
    assert_eq!(
        result.expect("same-host redirect should succeed"),
        "final content"
    );

    let event = rx.try_recv();
    assert!(
        !matches!(event, Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))),
        "expected no authorization prompt for a redirect to an already-granted host"
    );
}

/// Approving one pending tool call with "Always for <tool>" auto-resolves
/// sibling pending authorizations for the same tool in the same turn.
#[gpui::test]
async fn test_always_allow_resolves_pending_authorizations(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Two parallel tool calls, both require permission.
    for id in ["tool_id_1", "tool_id_2"] {
        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id: id.into(),
                name: ToolRequiringPermission::NAME.into(),
                raw_input: "{}".into(),
                input: language_model::LanguageModelToolUseInput::Json(json!({})),
                is_input_complete: true,
                thought_signature: None,
            }),
        );
    }
    fake.end_last(&model);

    let tool_call_auth_1 = next_tool_call_authorization(&mut events).await;
    let tool_call_auth_2 = next_tool_call_authorization(&mut events).await;

    // Approve the first with "always allow" — this persists a setting that
    // makes the tool unconditionally allowed. The second pending
    // authorization should resolve without user interaction.
    tool_call_auth_1
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("always_allow:tool_requiring_permission"),
            acp_v2::PermissionOptionKind::AllowAlways,
        ))
        .unwrap();
    cx.run_until_parked();

    // The second tool's receiver was dropped by the auto-resolve path, so
    // sending a late response should fail.
    let late_send = tool_call_auth_2
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("allow"),
            acp_v2::PermissionOptionKind::AllowOnce,
        ));
    assert!(
        late_send.is_err(),
        "expected tool 2's response receiver to be dropped after auto-resolve"
    );

    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    let results: Vec<_> = message
        .content
        .iter()
        .filter_map(|c| match c {
            language_model::MessageContent::ToolResult(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        2,
        "both tool calls should have produced results"
    );
    assert!(
        results.iter().all(|r| !r.is_error),
        "both results should be successful after auto-resolve, got: {:?}",
        results
    );
}

/// Externally editing settings (e.g. the user opening settings.json and
/// adding an `always_allow` rule) resolves pending authorization prompts
/// for tool calls that match the new rule.
#[gpui::test]
async fn test_external_settings_edit_resolves_pending_authorization(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_1".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    let tool_call_auth = next_tool_call_authorization(&mut events).await;

    // Simulate the user editing settings.json to globally allow the tool.
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            ToolRequiringPermission::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });
    cx.run_until_parked();

    // The pending prompt auto-resolves without the user clicking anything.
    let late_send = tool_call_auth
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("allow"),
            acp_v2::PermissionOptionKind::AllowOnce,
        ));
    assert!(
        late_send.is_err(),
        "response receiver should have been dropped after settings-driven auto-resolve"
    );

    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    let result = message
        .content
        .iter()
        .find_map(|c| match c {
            language_model::MessageContent::ToolResult(r) => Some(r),
            _ => None,
        })
        .expect("expected a tool result");
    assert!(!result.is_error, "tool should have been auto-allowed");
}

/// Externally adding a deny rule to settings dismisses a pending
/// authorization prompt and returns the tool call as denied.
#[gpui::test]
async fn test_external_deny_rule_resolves_pending_authorization(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_1".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    let tool_call_auth = next_tool_call_authorization(&mut events).await;

    // Simulate the user adding a deny default for the tool.
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.insert(
            ToolRequiringPermission::NAME.into(),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Deny),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        agent_settings::AgentSettings::override_global(settings, cx);
    });
    cx.run_until_parked();

    let late_send = tool_call_auth
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("allow"),
            acp_v2::PermissionOptionKind::AllowOnce,
        ));
    assert!(
        late_send.is_err(),
        "response receiver should have been dropped after deny auto-resolve"
    );

    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    let result = message
        .content
        .iter()
        .find_map(|c| match c {
            language_model::MessageContent::ToolResult(r) => Some(r),
            _ => None,
        })
        .expect("expected a tool result");
    assert!(
        result.is_error,
        "tool should have been auto-denied by the new rule"
    );
}

/// Unrelated settings changes must not spuriously resolve pending
/// authorizations: if the re-check still returns `Confirm`, the prompt
/// stays visible and waits for the user.
#[gpui::test]
async fn test_unrelated_settings_change_does_not_resolve_pending_authorization(
    cx: &mut TestAppContext,
) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_id_1".into(),
            name: ToolRequiringPermission::NAME.into(),
            raw_input: "{}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);

    let tool_call_auth = next_tool_call_authorization(&mut events).await;

    // Touch SettingsStore with a change that doesn't affect tool
    // permissions; the pending authorization should remain pending.
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.single_file_review = !settings.single_file_review;
        agent_settings::AgentSettings::override_global(settings, cx);
    });
    cx.run_until_parked();

    // The user still has to act — resolve with an Allow Once.
    tool_call_auth
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("allow"),
            acp_v2::PermissionOptionKind::AllowOnce,
        ))
        .expect("response receiver should still be alive");
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    let result = message
        .content
        .iter()
        .find_map(|c| match c {
            language_model::MessageContent::ToolResult(r) => Some(r),
            _ => None,
        })
        .expect("expected a tool result");
    assert!(!result.is_error);
}

/// Approving one pending tool call with "Always for <tool A>" must not
/// dismiss a sibling pending authorization for a *different* tool: the
/// persisted rule is scoped to tool A, so tool B's prompt stays visible
/// and waits for the user.
#[gpui::test]
async fn test_always_allow_does_not_resolve_unrelated_tool_authorization(cx: &mut TestAppContext) {
    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.add_tool(ToolRequiringPermission);
            thread.add_tool(ToolRequiringPermission2);
            thread.send(ClientUserMessageId::new(), ["abc"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Two parallel tool calls, each for a distinct tool with its own
    // permission scope.
    for (id, name) in [
        ("tool_id_1", ToolRequiringPermission::NAME),
        ("tool_id_2", ToolRequiringPermission2::NAME),
    ] {
        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id: id.into(),
                name: name.into(),
                raw_input: "{}".into(),
                input: language_model::LanguageModelToolUseInput::Json(json!({})),
                is_input_complete: true,
                thought_signature: None,
            }),
        );
    }
    fake.end_last(&model);

    let auth_a = next_tool_call_authorization(&mut events).await;
    let auth_b = next_tool_call_authorization(&mut events).await;

    // Match prompts back to their originating tools via the authorization
    // context so the test doesn't depend on scheduling order.
    let (auth_for_tool_1, auth_for_tool_2) = {
        let a_name = auth_a
            .context
            .as_ref()
            .expect("settings-driven authorization must carry a context")
            .tool_name
            .clone();
        if a_name == ToolRequiringPermission::NAME {
            (auth_a, auth_b)
        } else {
            (auth_b, auth_a)
        }
    };

    // Approve tool 1 with "always allow". Only tool 1's rule is persisted.
    auth_for_tool_1
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("always_allow:tool_requiring_permission"),
            acp_v2::PermissionOptionKind::AllowAlways,
        ))
        .unwrap();
    cx.run_until_parked();

    // Tool 2's receiver must still be alive: its permission is unrelated
    // to the rule that was just added, so its prompt stays pending.
    auth_for_tool_2
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            acp_v2::PermissionOptionId::new("allow"),
            acp_v2::PermissionOptionKind::AllowOnce,
        ))
        .expect("tool 2's response receiver should still be alive");
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().unwrap();
    let message = completion.messages.last().unwrap();
    let results: Vec<_> = message
        .content
        .iter()
        .filter_map(|c| match c {
            language_model::MessageContent::ToolResult(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        2,
        "both tool calls should have produced results"
    );
    assert!(
        results.iter().all(|r| !r.is_error),
        "both results should be successful, got: {:?}",
        results
    );
}

#[gpui::test]
async fn test_queued_message_ends_turn_at_boundary(cx: &mut TestAppContext) {
    init_test(cx);
    always_allow_tools(cx);

    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    // Add a tool so we can simulate tool calls
    thread.update(cx, |thread, _cx| {
        thread.add_tool(EchoTool);
    });

    // Start a turn by sending a message
    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Use the echo tool"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Simulate the model making a tool call
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "echo".into(),
            raw_input: r#"{"text": "hello"}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "hello"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::ToolUse),
    );

    // Request that the turn end at the next boundary (a "steering" queued message)
    thread.update(cx, |thread, _cx| {
        thread.set_end_turn_at_next_boundary(true);
    });

    // Now end the stream - tool will run, and the boundary check should see the queue
    fake.end_last(&model);

    // Collect all events until the turn stops
    let all_events = collect_events_until_stop(&mut events, cx).await;

    // Verify we received the tool call event
    let tool_call_ids: Vec<_> = all_events
        .iter()
        .filter_map(|e| match e {
            Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tc)))
                if tc.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending) =>
            {
                Some(tc.tool_call_id.to_string())
            }
            _ => None,
        })
        .collect();
    // User message is index 0, so the tool call is scoped to index 1 (see
    // `scoped_tool_call_id`).
    assert_eq!(
        tool_call_ids,
        vec![scoped_tool_call_id(1, &"tool_1".into()).to_string()],
        "Should have received a tool call event for our echo tool"
    );

    // The turn should have stopped with EndTurn
    let stop_reasons = stop_events(all_events);
    assert_eq!(
        stop_reasons,
        vec![acp_v2::StopReason::EndTurn],
        "Turn should have ended after tool completion due to queued message"
    );

    // Verify the boundary flag is still set
    thread.update(cx, |thread, _cx| {
        assert!(
            thread.end_turn_at_next_boundary(),
            "Should still have the end-turn-at-boundary flag set"
        );
    });

    // Thread should be idle now
    thread.update(cx, |thread, _cx| {
        assert!(
            thread.is_turn_complete(),
            "Thread should not be running after turn ends"
        );
    });
}

#[gpui::test]
async fn test_queued_message_does_not_end_turn_without_boundary_flag(cx: &mut TestAppContext) {
    init_test(cx);
    always_allow_tools(cx);

    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(EchoTool);
    });

    let mut events = thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Use the echo tool"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "echo".into(),
            raw_input: r#"{"text": "hello"}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "hello"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::ToolUse),
    );

    // Default behavior: even though a message is conceptually queued, we do NOT
    // set the boundary flag, so the agent must keep going past the tool boundary
    // (running to completion) rather than ending the turn early.
    fake.end_last(&model);
    cx.run_until_parked();

    // The agent should have issued a fresh completion request with the tool
    // results instead of stopping — proof it continued past the boundary.
    let continuation = fake.pending_completions();
    assert_eq!(
        continuation.len(),
        1,
        "Without the boundary flag, the turn should continue with another completion request"
    );

    // Let the continuation finish the turn naturally.
    fake.send_last_text(&model, "All done");
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
    );
    fake.end_last(&model);

    let all_events = collect_events_until_stop(&mut events, cx).await;
    let stop_reasons = stop_events(all_events);
    assert_eq!(
        stop_reasons,
        vec![acp_v2::StopReason::EndTurn],
        "Turn should end only after the agent finishes, not at the tool boundary"
    );
}

#[gpui::test]
async fn test_streaming_tool_error_breaks_stream_loop_immediately(cx: &mut TestAppContext) {
    init_test(cx);
    always_allow_tools(cx);

    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(StreamingFailingEchoTool {
            receive_chunks_until_failure: 1,
        });
    });

    let _events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Use the streaming_failing_echo tool"],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    let tool_use = LanguageModelToolUse {
        id: "call_1".into(),
        name: StreamingFailingEchoTool::NAME.into(),
        raw_input: "hello".into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({})),
        is_input_complete: false,
        thought_signature: None,
    };

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(tool_use.clone()),
    );

    cx.run_until_parked();

    let completions = fake.pending_completions();
    let last_completion = completions.last().unwrap();

    assert_eq!(
        last_completion.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Use the streaming_failing_echo tool".into()],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![language_model::MessageContent::ToolUse(tool_use.clone())],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![language_model::MessageContent::ToolResult(
                    LanguageModelToolResult {
                        tool_use_id: tool_use.id.clone(),
                        tool_name: tool_use.name,
                        is_error: true,
                        content: vec!["failed".into()],
                        output: Some("failed".into()),
                        loaded_tools: Vec::new(),
                    }
                )],
                cache: true,
                reasoning_details: None,
            },
        ]
    );
}

#[gpui::test]
async fn test_streaming_tool_error_waits_for_prior_tools_to_complete(cx: &mut TestAppContext) {
    init_test(cx);
    always_allow_tools(cx);

    let ThreadTest {
        model,
        fake,
        thread,
        ..
    } = setup(cx, TestModel::Fake).await;

    let (complete_streaming_echo_tool_call_tx, complete_streaming_echo_tool_call_rx) =
        oneshot::channel();

    thread.update(cx, |thread, _cx| {
        thread.add_tool(
            StreamingEchoTool::new().with_wait_until_complete(complete_streaming_echo_tool_call_rx),
        );
        thread.add_tool(StreamingFailingEchoTool {
            receive_chunks_until_failure: 1,
        });
    });

    let _events = thread
        .update(cx, |thread, cx| {
            thread.send(
                ClientUserMessageId::new(),
                ["Use the streaming_echo tool and the streaming_failing_echo tool"],
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "call_1".into(),
            name: StreamingEchoTool::NAME.into(),
            raw_input: "hello".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({ "text": "hello" })),
            is_input_complete: false,
            thought_signature: None,
        }),
    );
    let first_tool_use = LanguageModelToolUse {
        id: "call_1".into(),
        name: StreamingEchoTool::NAME.into(),
        raw_input: "hello world".into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({ "text": "hello world" })),
        is_input_complete: true,
        thought_signature: None,
    };
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(first_tool_use.clone()),
    );
    let second_tool_use = LanguageModelToolUse {
        name: StreamingFailingEchoTool::NAME.into(),
        raw_input: "hello".into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({ "text": "hello" })),
        is_input_complete: false,
        thought_signature: None,
        id: "call_2".into(),
    };
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(second_tool_use.clone()),
    );

    cx.run_until_parked();

    complete_streaming_echo_tool_call_tx.send(()).unwrap();

    cx.run_until_parked();

    let completions = fake.pending_completions();
    let last_completion = completions.last().unwrap();

    assert_eq!(
        last_completion.messages[1..],
        vec![
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![
                    "Use the streaming_echo tool and the streaming_failing_echo tool".into()
                ],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![
                    language_model::MessageContent::ToolUse(first_tool_use.clone()),
                    language_model::MessageContent::ToolUse(second_tool_use.clone())
                ],
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![
                    language_model::MessageContent::ToolResult(LanguageModelToolResult {
                        tool_use_id: second_tool_use.id.clone(),
                        tool_name: second_tool_use.name,
                        is_error: true,
                        content: vec!["failed".into()],
                        output: Some("failed".into()),
                        loaded_tools: Vec::new(),
                    }),
                    language_model::MessageContent::ToolResult(LanguageModelToolResult {
                        tool_use_id: first_tool_use.id.clone(),
                        tool_name: first_tool_use.name,
                        is_error: false,
                        content: vec!["hello world".into()],
                        output: Some("hello world".into()),
                        loaded_tools: Vec::new(),
                    }),
                ],
                cache: true,
                reasoning_details: None,
            },
        ]
    );
}

#[gpui::test]
async fn test_mid_turn_model_and_settings_refresh(cx: &mut TestAppContext) {
    let ThreadTest {
        model: model_a,
        fake,
        thread,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, _cx| {
        thread.add_tool(EchoTool);
        thread.add_tool(DelayTool);
    });

    // Set up two profiles: profile-a has both tools, profile-b has only DelayTool.
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "profiles": {
                    "profile-a": {
                        "name": "Profile A",
                        "tools": {
                            EchoTool::NAME: true,
                            DelayTool::NAME: true,
                        }
                    },
                    "profile-b": {
                        "name": "Profile B",
                        "tools": {
                            DelayTool::NAME: true,
                        }
                    }
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();

    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("profile-a".into()), cx);
        thread.set_thinking_enabled(false, cx);
    });

    // Send a message — first iteration starts with model A, profile-a, thinking off.
    thread
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["test mid-turn refresh"], cx)
        })
        .unwrap();
    cx.run_until_parked();

    // Verify first request has both tools and thinking disabled.
    let completions = fake.pending_completions_for(&model_a);
    assert_eq!(completions.len(), 1);
    let first_tools = tool_names_for_completion(&completions[0]);
    assert_eq!(first_tools, vec![DelayTool::NAME, EchoTool::NAME]);
    assert!(!completions[0].thinking_allowed);

    // Model A responds with an echo tool call.
    fake.send_last_event(
        &model_a,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "echo".into(),
            raw_input: r#"{"text":"hello"}"#.into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"text": "hello"})),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model_a);

    // Before the next iteration runs, switch to profile-b (only DelayTool),
    // swap in a new model, and enable thinking.
    let model_b = fake.update_model("model-b", |model| {
        model.name = LanguageModelName::from("Model B".to_string());
        model.supports_thinking = true;
    });
    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("profile-b".into()), cx);
        thread.set_model(model_b.clone(), cx);
        thread.set_thinking_enabled(true, cx);
    });

    // Run until parked — processes the echo tool call, loops back, picks up
    // the new model/profile/thinking, and makes a second request to model B.
    cx.run_until_parked();

    // The second request should have gone to model B.
    let model_b_completions = fake.pending_completions_for(&model_b);
    assert_eq!(
        model_b_completions.len(),
        1,
        "second request should go to model B"
    );

    // Profile-b only has DelayTool, so echo should be gone.
    let second_tools = tool_names_for_completion(&model_b_completions[0]);
    assert_eq!(second_tools, vec![DelayTool::NAME]);

    // Thinking should now be enabled.
    assert!(model_b_completions[0].thinking_allowed);
}

#[gpui::test]
async fn test_recv_returns_serde_error_not_generic_message(_cx: &mut TestAppContext) {
    #[derive(Debug, Deserialize)]
    struct ToolWithRequiredFields {
        _command: String,
        _cd: String,
    }

    let (mut sender, input): (ToolInputSender, ToolInput<ToolWithRequiredFields>) =
        ToolInput::test();

    sender.send_full(json!({"_command": "ls"}));

    let error = input
        .recv()
        .await
        .expect_err("should fail with missing field");
    let error_message = error.to_string();

    assert!(
        error_message.contains("missing field"),
        "Expected serde error about missing field, got: {error_message}"
    );
    assert!(
        !error_message.contains("tool input was not fully received"),
        "Should not contain generic error message, got: {error_message}"
    );
}

#[gpui::test]
async fn test_next_returns_serde_error_for_streaming_tools(_cx: &mut TestAppContext) {
    #[derive(Debug, Deserialize)]
    struct StreamingToolInput {
        _text: String,
        _count: u32,
    }

    let (mut sender, mut input): (ToolInputSender, ToolInput<StreamingToolInput>) =
        ToolInput::test();

    sender.send_partial(json!({"_text": "hello"}));
    sender.send_full(json!({"_text": "hello"}));

    let partial = input.next().await.expect("partial should succeed");
    assert!(matches!(partial, ToolInputPayload::Partial(_)));

    let error_message = input
        .next()
        .await
        .err()
        .expect("full with missing field should fail")
        .to_string();

    assert!(
        error_message.contains("missing field"),
        "Expected serde error about missing field, got: {error_message}"
    );
}

#[gpui::test]
async fn test_recv_still_reports_channel_closed_when_no_data(_cx: &mut TestAppContext) {
    #[derive(Debug, Deserialize)]
    struct AnyInput {
        _value: String,
    }

    let (sender, input): (ToolInputSender, ToolInput<AnyInput>) = ToolInput::test();

    drop(sender);

    let error = input
        .recv()
        .await
        .expect_err("should fail when channel closes");
    let error_message = error.to_string();

    assert!(
        error_message.contains("tool input was not fully received"),
        "Expected channel-closed error, got: {error_message}"
    );
}

const SUBAGENT_CONTEXT_LIMIT_WARNING: &str = "The agent is nearing the end of its context window and has been stopped. You can prompt the thread again to have the agent wrap up or hand off its work.";

struct SubagentCompactionTest {
    _agent: Entity<NativeAgent>,
    _acp_thread: Entity<AcpThread>,
    parent: Entity<Thread>,
    thread: Entity<Thread>,
    environment: NativeThreadEnvironment,
    handle: Rc<dyn SubagentHandle>,
    fake: Arc<FakeLanguageModelProvider>,
    /// The model the subagent thread sends to.
    model: LanguageModel,
}

impl SubagentCompactionTest {
    async fn new(cx: &mut TestAppContext) -> Self {
        Self::new_with_files(json!({}), cx).await
    }

    async fn new_with_files(files: serde_json::Value, cx: &mut TestAppContext) -> Self {
        let fake = init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.auto_compact.enabled = true;
            settings.auto_compact.threshold = AutoCompactThreshold::Percentage(0.9);
            for profile in settings.profiles.values_mut() {
                profile
                    .tools
                    .insert(EchoTool::NAME.to_string().into(), true);
            }
            AgentSettings::override_global(settings, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), files).await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let store = cx.new(ThreadStore::new);
        let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| connection.new_session(project, PathList::new(&[Path::new("")]), cx))
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let parent = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        let model = fake.model("fake");
        parent.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let environment = NativeThreadEnvironment {
            agent: agent.downgrade(),
            thread: parent.downgrade(),
            acp_thread: acp_thread.downgrade(),
        };
        let handle = cx
            .update(|cx| environment.create_subagent_thread("subagent".to_string(), None, cx))
            .unwrap();
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&handle.id()).unwrap().thread.clone()
        });
        thread.update(cx, |thread, _| thread.add_tool(EchoTool));
        cx.run_until_parked();
        Self {
            _agent: agent,
            _acp_thread: acp_thread,
            parent,
            thread,
            environment,
            handle,
            fake,
            model,
        }
    }

    fn configure_compaction(
        &self,
        enabled: bool,
        max_tokens: u64,
        max_output_tokens: Option<u64>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.auto_compact.enabled = enabled;
            AgentSettings::override_global(settings, cx);
        });
        let model = self.fake.update_model("fake", |model| {
            model.max_token_count = max_tokens;
            model.max_input_tokens = max_tokens;
            model.max_output_tokens = max_output_tokens;
        });
        self.thread
            .update(cx, |thread, cx| thread.set_model(model, cx));
    }

    fn send(&self, message: &str, cx: &mut TestAppContext) -> Task<Result<String>> {
        let send = cx.update(|cx| self.handle.send(message.to_string(), &cx.to_async()));
        cx.run_until_parked();
        send
    }

    fn update_usage(&self, input_tokens: u64, cx: &mut TestAppContext) {
        self.fake.send_last_event(
            &self.model,
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens,
                ..TokenUsage::default()
            }),
        );
        cx.run_until_parked();
    }

    fn tool_round(&self, input_tokens: u64, cx: &mut TestAppContext) {
        self.fake.send_last_text(&self.model, "partial work");
        self.update_usage(input_tokens, cx);
        self.assert_running(cx);
        self.fake.send_last_event(
            &self.model,
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id: "echo_1".into(),
                name: EchoTool::NAME.into(),
                raw_input: r#"{"text":"tool output"}"#.to_string(),
                input: language_model::LanguageModelToolUseInput::Json(
                    json!({"text": "tool output"}),
                ),
                is_input_complete: true,
                thought_signature: None,
            }),
        );
        self.fake.end_last(&self.model);
        cx.run_until_parked();
    }

    fn compaction_request(&self) -> LanguageModelRequest {
        let mut requests = self.fake.pending_completions();
        assert_eq!(requests.len(), 1);
        let request = requests.pop().unwrap();
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        request
    }

    fn fail_compaction(
        &self,
        status: http_client::StatusCode,
        retry_after: Option<Duration>,
        cx: &mut TestAppContext,
    ) {
        let request = self.compaction_request();
        self.fake.send_text(&self.model, &request, "failed summary");
        self.fake.send_error(
            &self.model,
            &request,
            LanguageModelCompletionError::from_http_status(
                LanguageModelProviderName::new("test"),
                status,
                "compaction provider error".to_string(),
                retry_after,
            ),
        );
        self.fake.end_stream(&self.model, &request);
        cx.run_until_parked();
    }

    async fn assert_no_compaction(&self, cx: &mut TestAppContext) {
        let saved = self
            .thread
            .read_with(cx, |thread, cx| thread.to_db(cx))
            .await;
        assert_eq!(
            saved
                .messages
                .iter()
                .filter(|message| matches!(&***message, Message::Compaction(_)))
                .count(),
            0
        );
    }

    fn assert_running(&self, cx: &mut TestAppContext) {
        self.parent.read_with(cx, |thread, cx| {
            assert_eq!(thread.running_subagent_ids(cx), vec![self.handle.id()])
        });
        self.thread
            .read_with(cx, |thread, _| assert!(!thread.is_turn_complete()));
    }

    fn assert_stopped(&self, cx: &mut TestAppContext) {
        self.parent.read_with(cx, |thread, cx| {
            assert_eq!(thread.running_subagent_ids(cx), Vec::new())
        });
        self.thread
            .read_with(cx, |thread, _| assert!(thread.is_turn_complete()));
    }
}

/// Opens a saved copy of `thread`, the way reopening it after restarting Zed does.
fn thread_from_db(
    thread: &Entity<Thread>,
    db_thread: DbThread,
    project_context: &Entity<ProjectContext>,
    cx: &mut TestAppContext,
) -> Entity<Thread> {
    cx.update(|cx| {
        let thread = thread.read(cx);
        let project = thread.project.clone();
        let context_server_registry = thread.context_server_registry.clone();
        let templates = thread.templates.clone();
        cx.new(|cx| {
            Thread::from_db(
                acp_v2::SessionId::new("reopened"),
                db_thread,
                project,
                project_context.clone(),
                context_server_registry,
                templates,
                cx,
            )
        })
    })
}

fn last_user_text(thread: &Thread) -> String {
    let Some(Message::User(message)) = thread.last_message() else {
        panic!("the thread should end with a user message");
    };
    message
        .content
        .iter()
        .map(|content| match content {
            UserMessageContent::Text(text) => text.as_str(),
            _ => "",
        })
        .collect()
}

#[gpui::test]
async fn test_background_command_running_when_saved_is_reported_as_interrupted(
    cx: &mut TestAppContext,
) {
    let ThreadTest {
        model,
        fake,
        thread,
        project_context,
        ..
    } = setup(cx, TestModel::Fake).await;

    thread.update(cx, |thread, cx| {
        let terminal = Rc::new(FakeTerminalHandle::new_never_exits(cx));
        thread.register_background_command(
            acp_v2::TerminalId::new("term-1"),
            "make test".into(),
            terminal,
            cx,
        );
    });

    let db_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
    assert_eq!(
        db_thread.background_work,
        vec![DbBackgroundWork::Command {
            terminal_id: acp_v2::TerminalId::new("term-1"),
            command: "make test".into(),
        }]
    );

    let reopened = thread_from_db(&thread, db_thread, &project_context, cx);
    cx.run_until_parked();
    let notice = reopened.read_with(cx, |thread, _| {
        assert!(!thread.has_background_work());
        last_user_text(thread)
    });
    assert_eq!(
        background_result_source(&notice),
        Some(BackgroundResultSource::Command(Some(
            acp_v2::TerminalId::new("term-1")
        )))
    );
    assert!(notice.contains("status=\"interrupted\""), "{notice}");
    assert!(notice.contains("Command: make test"), "{notice}");
    assert!(
        fake.pending_completions_for(&model).is_empty(),
        "reopening the thread should not start a turn"
    );

    let saved_again = reopened.read_with(cx, |thread, cx| thread.to_db(cx)).await;
    assert!(
        saved_again.background_work.is_empty(),
        "the command was reported once and should not be reported again"
    );

    reopened
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["What happened?"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let request = fake
        .pending_completions_for(&model)
        .pop()
        .expect("the user's message should start a turn");
    let sent = request
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n");
    let notice_at = sent
        .find("<background_command_result terminal_id=\"term-1\"")
        .unwrap_or_else(|| panic!("the model should read the notice: {sent}"));
    let question_at = sent.find("What happened?").unwrap();
    assert!(
        notice_at < question_at,
        "the notice should come before the user's message: {sent}"
    );
}

#[gpui::test]
async fn test_background_agent_running_when_saved_is_reported_as_interrupted(
    cx: &mut TestAppContext,
) {
    let ThreadTest {
        model,
        fake,
        thread,
        project_context,
        ..
    } = setup(cx, TestModel::Fake).await;

    let subagent = cx.update(|cx| {
        let parent = thread.read(cx);
        let project = parent.project.clone();
        let context_server_registry = parent.context_server_registry.clone();
        let templates = parent.templates.clone();
        cx.new(|cx| {
            let mut subagent = Thread::new(
                project,
                project_context.clone(),
                context_server_registry,
                templates,
                Some(model.clone()),
                cx,
            );
            subagent.set_title("Run the test suite".into(), cx);
            subagent
        })
    });
    let subagent_id = subagent.read_with(cx, |subagent, _| subagent.id().clone());
    thread.update(cx, |thread, cx| {
        thread.register_background_subagent(subagent.downgrade(), cx)
    });

    let db_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
    assert_eq!(
        db_thread.background_work,
        vec![DbBackgroundWork::Agent {
            session_id: subagent_id.clone(),
            title: "Run the test suite".into(),
        }]
    );

    let reopened = thread_from_db(&thread, db_thread, &project_context, cx);
    cx.run_until_parked();
    let notice = reopened.read_with(cx, |thread, _| {
        assert!(!thread.has_background_work());
        last_user_text(thread)
    });
    assert_eq!(
        background_result_source(&notice),
        Some(BackgroundResultSource::Agent(subagent_id))
    );
    assert!(notice.contains("status=\"interrupted\""), "{notice}");
    assert!(notice.contains("Run the test suite"), "{notice}");
    assert!(
        fake.pending_completions_for(&model).is_empty(),
        "reopening the thread should not start a turn"
    );

    let saved_again = reopened.read_with(cx, |thread, cx| thread.to_db(cx)).await;
    assert!(
        saved_again.background_work.is_empty(),
        "the agent was reported once and should not be reported again"
    );

    reopened
        .update(cx, |thread, cx| {
            thread.send(ClientUserMessageId::new(), ["Is it done?"], cx)
        })
        .unwrap();
    cx.run_until_parked();
    let request = fake
        .pending_completions_for(&model)
        .pop()
        .expect("the user's message should start a turn");
    let sent = request
        .messages
        .iter()
        .map(|message| message.string_contents())
        .collect::<Vec<_>>()
        .join("\n");
    let notice_at = sent
        .find("<background_agent_result session_id=")
        .unwrap_or_else(|| panic!("the model should read the notice: {sent}"));
    let question_at = sent.find("Is it done?").unwrap();
    assert!(
        notice_at < question_at,
        "the notice should come before the user's message: {sent}"
    );
}
