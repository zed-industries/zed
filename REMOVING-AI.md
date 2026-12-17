# Removing AI from Zed

The [Windows baseline](#baseline-results) at `329ef48754` is complete. [Milestone 2](#2-remove-entry-points-and-automatic-startup) is in progress.

## Goal

Ship a Zed fork with no built-in AI. Remove the implementation, dependencies, configuration and entry points from the repository. A fresh install and an upgraded profile must behave the same way, even if the old profile explicitly enabled AI. Keep one build configuration without a permanent AI feature flag.

Preserve GPUI, editing, ordinary language-server completion, snippets, diagnostics, formatting, refactoring, debugging, Git, the project panel, terminals, tasks, extensions, remote development and collaboration. Keep accounts and networking used by those features. Users can still run arbitrary programs in a terminal or use their own language servers.

## Why start at the application boundary?

The existing `disable_ai` setting helps identify affected behavior. It cannot remove compiled dependencies. At the baseline, [application startup](crates/zed/src/main.rs) initialized providers, agents and predictions, while [workspace setup](crates/zed/src/zed.rs) separately managed panels, status items and keybindings. Removing the panel alone leaves other entry points active. Deleting the crates first breaks unrelated consumers.

Work from callers toward dependencies. Make each numbered milestone a reviewable series of buildable commits. Keep behavior changes separate from bulk deletions so regressions are easier to isolate. Close each milestone only after its checks pass.

## Roadmap

### 1. Establish a baseline and map dependencies

- [x] Build and launch the unmodified editor. Record the revision, operating system, Rust toolchain, build profile and any existing test failures.
- [x] Use disposable profiles to compare defaults, `disable_ai: true` and an existing AI-enabled configuration. Record the commands, panels, settings, menus, keybindings and startup activity that differ. Use dummy credentials and avoid sending project contents to providers.
- [x] Inventory direct, transitive, optional, build and test dependencies. Include the CLI, remote server, collaboration service, examples, benchmarks, CI jobs and packaging scripts. The [workspace manifest](Cargo.toml) defaults to the editor alone.
- [x] For each candidate below, record its remaining callers and decide whether to delete it outright or first move shared behavior into an existing non-AI module.

**Exit check** — The baseline editor works, failures are documented and every candidate has a removal path. Repeat the same smoke tests after each milestone.

### 2. Remove entry points and automatic startup

- [x] Remove Agent panel startup, saved-panel restoration and on-demand creation from the workspace sidebar. Retire agent and skill links without logging their payloads.
- [x] Remove app-level registration of model providers, Copilot, web search, predictions, ACP tools, the agent registry, LLM token refresh and the user instruction-file watcher.
- [x] Remove AI onboarding, the Agent launchpad card, Agentic layout, panel menu entry, prediction status item, editor and terminal selection sharing, Vim `:AI` and bundled AI shortcuts. Ignore legacy user shortcuts for retired actions.
- [x] Replace the editor's visibility-toggle tests with absence checks for fresh and restored workspaces, old settings, menus, keymaps and links.
- [x] Remove the AI category, model configuration, provider authentication, skills, agent tools and MCP setup from Settings. Remove scattered Agent and prediction controls, including per-language settings.
- [x] Remove Git commit generation, model selection, AI review and conflict resolution actions. Retain the manual commit editor, branch comparisons and manual merge choices.
- [ ] Remove remaining thread and agent controls from the workspace sidebar while keeping project switching. Decouple multi-workspace availability from `disable_ai` and `agent.enabled`.
- [ ] Audit the remaining command palette actions, sign-in prompts, subscription offers and old settings links.
- [ ] Remove background provider discovery, downloads, authentication, timers, telemetry and requests tied to these features. Check both local and remote project startup.
- [ ] Rebuild the editor and repeat the three [interactive profiles](#interactive-profiles-and-session-restore) and network checks before closing this milestone.

**First pass on Windows** — The normal and build dependency tree for `zed` fell from 44 to 28 of the 48 candidates in the baseline inventory. The tree no longer included `language_models`, `language_models_cloud`, `acp_tools` or `web_search_providers`. The workspace still contains their sources. The separate visual test runner still uses model providers.

**Windows checks on 2026-12-16**

| Check | Result |
| --- | --- |
| `cargo check --locked --offline -p zed --bin zed` | Passed after allowing the WebRTC build script to fetch its Windows dependency. The build script also warned that the ConPTY download failed. |
| `cargo test --locked --offline -p zed --bin zed` | 145 passed. The existing `test_window_edit_state_restoring_enabled` timing test was ignored. |
| `cargo test --locked --offline -p title_bar --lib` | 7 passed. |
| `cargo test --locked --offline -p terminal_view --lib terminal_selection_menu_without_agent` | 1 passed. |
| Bundled keymaps | Parsed 20 files with 4,196 bindings. The editor tests also check for registered AI actions across bundled maps. |

The fork maintainer subsequently built and ran the first pass in release mode and reported that it appeared to work.

**Settings and Git pass on Windows** — The editor tree now reaches 26 candidates. Removing the Settings dependencies dropped `codestral` and `edit_prediction_ui`. Existing settings files are left in place. Shared schemas and defaults still recognize old AI keys.

The sidebar still looks up a thread title model and uses the thread store and two metadata stores. It is the next consumer to detach before removing those initializers. The old commit prompt is in `prompt_store` for comparison with customized prompts during legacy data migration. Git no longer loads it. The baseline inventory below is historical.

| Windows check | Settings and Git pass |
| --- | --- |
| `cargo check --locked --offline -p zed --bin zed` | Passed with the ConPTY download warning. |
| `cargo test --locked --offline -p settings_ui --lib` | 27 passed, including an AI-enabled profile, a retired skills link and navigation back to regular settings. |
| `cargo test --locked --offline -p git_ui --lib` | 237 passed, including drafts, commits, staging, branch diffs and conflicts. |
| `cargo test --locked --offline -p zed --bin zed` | 145 passed, one existing timing-sensitive test ignored. |
| Bundled keymaps | Parsed 20 files with 4,187 bindings. Removed generation and AI review shortcuts for all three platforms. |

The release build, interactive profiles, network checks and macOS visual tests have yet to be repeated for these changes.

**Exit check** — No built-in AI commands or UI appear. Opening an old workspace, changing settings or following an old agent link cannot start an AI feature or crash the editor.

### 3. Detach shared editor components

| Area | Work | Regression check |
| --- | --- | --- |
| [Editor](crates/editor) | Remove prediction types, providers, inline suggestions specific to AI and prediction acceptance paths. | Tab, snippets, LSP completion, code actions and undo still work. |
| [Workspace](crates/workspace) and [terminal](crates/terminal_view) | Remove agent settings, thread actions and selection sharing. | Restore panes, select and copy terminal text, follow paths and open a terminal from the tree. |
| [Git UI](crates/git_ui) | Removed generation and agent handlers in Milestone 2. Retire the shared action definitions when cleaning up legacy keybindings. | Stage changes, edit a message manually, commit and review diffs. |
| [Project](crates/project) and [remote server](crates/remote_server) | Remove AI context servers, agent skills, handlers and related test dependencies. | Open local and remote projects, run tasks and observe file changes. |
| [Settings UI](crates/settings_ui) and [defaults](assets/settings/default.json) | Remove AI settings, schemas, provider lists and conditional visibility logic. | Edit ordinary settings and load old profiles without losing unrelated preferences. |
| [Extensions](crates/extension) and [extension API](crates/extension_api) | Remove agent and context-server discovery, registration and execution. Audit versioned extension interfaces before changing them. | Load an existing language extension and a theme. Check mixed-purpose extensions retain non-AI functionality. |

- [ ] Audit shared protocols, generated bindings, database migrations and saved layouts. Preserve wire identifiers and migration history needed to open existing data. Retain only inert compatibility definitions where removal would break unrelated features, and document each exception.
- [ ] Ignore retired settings and stale panel state safely. Remove `disable_ai` from active configuration. Do not delete user settings, stored credentials, conversation history or project files.

**Exit check** — Shared components compile without AI libraries. Non-AI workflows pass with both fresh and legacy profiles.

### 4. Delete unused implementations and dependencies

Use this inventory as a starting point. Verify reverse dependencies before deleting each group.

| Group | Candidates |
| --- | --- |
| Agents and tools | `agent`, `agent_ui`, `agent_ui_benchmarks`, `agent_servers`, `agent_settings`, `agent_skills`, `ai_onboarding`, `acp_thread`, `acp_tools`, `context_server`, `prompt_store`, `web_search_providers` |
| Copilot | `copilot`, `copilot_chat`, `copilot_ui` |
| Edit predictions | `edit_prediction`, `edit_prediction_ui`, `edit_prediction_types`, `edit_prediction_context`, `edit_prediction_metrics`, `edit_prediction_cli`, `zeta_prompt` |
| Models | `language_model`, `language_model_core`, `language_model_selector`, `language_models`, `language_models_cloud`, `cloud_llm_client` |
| Providers | `anthropic`, `bedrock`, `mistral`, `ollama`, `open_ai`, `openai_subscribed`, `x_ai_subscribed` and other providers found during the audit |

- [ ] Remove remaining AI-specific service endpoints, RPC handlers, tools, fixtures and tests. Preserve shared HTTP, authentication, sandboxing and collaboration infrastructure.
- [ ] Delete unused crate directories with their workspace entries, feature references, profile overrides, SDKs and protocol dependencies. Update the lockfile without unrelated upgrades.
- [ ] Remove obsolete assets, prompts, documentation, examples, build steps and CI jobs. Review search hits individually. HTTP user agents, SSH agents and ordinary completion code have unrelated purposes.

**Exit check** — Cargo resolves every remaining workspace member. Neither shipped binaries nor test targets depend on the removed packages. No supported build option restores AI.

### 5. Verify the release and prevent regressions

- [ ] Run the checks below and the repository's platform CI. Build packaged artifacts and repeat the smoke tests on Windows, macOS and Linux. Record any untested platforms explicitly.
- [ ] In an isolated environment, inspect child processes and outbound requests during startup, editing, completion, Git use, terminal use and remote connection. Verify that no built-in AI process starts, provider is contacted or model is downloaded. Distinguish ordinary update, extension, collaboration and language-server traffic.
- [ ] Check upgraded profiles containing stale shortcuts, panel layouts, provider settings and agent links. Verify unrelated shortcuts and layouts survive a restart.
- [ ] Add a CI check against Cargo metadata for removed packages and AI-specific SDKs. Pair it with UI absence tests and review upstream changes for new providers or renamed integrations.

**Done** — All five milestones pass. Record the tested revision, results and any inert compatibility definitions retained. A hidden panel or a clean dependency graph alone is insufficient evidence.

## Verification commands

Run from the repository root. Repeat applicable checks after each change and record the results under the current milestone.

```sh
cargo metadata --locked --format-version 1 --no-deps
cargo tree --locked -p zed -e normal,build
cargo tree --locked -p remote_server -e normal,build
cargo check --locked -p zed -p remote_server
cargo build --locked -p zed --bin zed
```

During the inventory, repeat the reverse lookup for each candidate while it still exists. Inspect manifests separately for inactive features.

```sh
cargo tree --locked --workspace --target all -e all -i agent_settings
cargo tree --locked --workspace --target all -e all -i language_model
cargo tree --locked --workspace --target all -e all -i edit_prediction_types
```

Run affected tests per commit. Use the broader workspace check on supported hosts with the required platform dependencies. Compare failures with the baseline.

```sh
cargo test --locked -p zed --bin zed
cargo test --locked -p editor -p project_panel -p terminal_view --lib
cargo check --locked --workspace --all-targets
./script/clippy
```

On Windows, use the repository's PowerShell wrapper `./script/clippy.ps1`.

## After removal

Keep terminal changes separate so regressions can be attributed to the right work. The next feature is for the graphical project tree to follow the active integrated shell's working directory after `cd`, without taking focus from the terminal. Then explore opening files graphically on `cat` while preserving normal output, pipes and redirection. Neither feature is part of this roadmap's completion criteria.

## Baseline results

### Release smoke test

On 2026-12-16 the checkout was at 329ef4875474f3074993e546f7f64034836ef073. The user built the release executable with `cargo build --release`. The existing Windows x64 MSVC executable measured 394,653,184 bytes. Host build 10.0.26300, rustc 1.100.0 (0ef1bc386), Cargo 1.100.0 (3acc79c0c). Build duration and compiler selection at build time were not recorded.

Launched the release executable three times with separate `--user-data-dir` paths, no project, ZED_STATELESS=1, telemetry and updates disabled, dummy OpenAI and Anthropic keys and a refusing proxy at 127.0.0.1:1. Each process stayed alive through the seven-second check. Hidden windows did not respond to CloseMainWindow, so the three test processes were stopped explicitly. This checks startup logs only. It does not exercise persistence, graceful shutdown or interactive UI.

| AI settings | ACP registry request | llama.cpp and LM Studio model discovery |
| --- | --- | --- |
| Defaults | Attempted | Both attempted |
| disable_ai = true | No matching log entry | No matching log entry |
| disable_ai = false, agent enabled, OpenAI gpt-4o | Attempted | Both attempted |

All three runs logged in-memory database fallback, Windows destination-list access denied and a blocked HTML extension download. The model probes targeted localhost ports 8080 and 1234. These are failed requests observed in logs, not a complete network trace.

### Interactive profiles and session restore

Repeated the comparison with the same release executable, separate persistent data directories, synthetic plain-text projects and the same network precautions. Kept all projects in Restricted Mode. Closed all test windows normally. No prompts were submitted.

| Check | AI defaults or explicitly enabled | AI disabled |
| --- | --- | --- |
| Command palette | Default profile listed `agent: new thread` and `agent: focus agent` | Searching for `agent: new thread` returned no matches |
| Ctrl+Shift+/ | Opened New Zed Agent Thread with onboarding and a model picker in the enabled profile | Left the editor open without an Agent panel |
| Status bar and completion menu | Agent and prediction controls visible. Enabled profile showed an additional prediction row above word completion. | Controls and prediction row absent |
| Startup logs | Both profiles logged failed ACP registry, Ollama and Anthropic requests | No matching entries on fresh launch or after restoring the old layout |

**Session restore.** Set `restore_on_startup` to `last_session`. Closed the enabled profile with the Agent panel open and relaunched with only its data directory. The file, project tree and Agent panel returned. Closed again, set `disable_ai` to true while retaining the agent and model settings, then relaunched the same way. The file and tree returned without the Agent panel. Repeat this test against the modified binary during removal.

**Remaining UI.** Even with Disable AI checked, Settings → AI still exposed thread sidebar preferences, LLM Providers, External Agents and MCP Servers. At the baseline, the View menu conditionally included Agent Panel and the Windows keymap assigned Ctrl+Alt+E to prediction toggling.

**Completion regression check.** With the default fallback setting, the initial plain-text check produced indentation. For a reproducible check, set `completions.words` to `"enabled"` in each disposable profile. Put `baselineCompletion` on line one and `baseli` on line two. With the caret at the end, Ctrl+Space followed by Tab completed the word in all three profiles. Undo restored the prefix. This covers buffer words only. Language servers were inactive in Restricted Mode.

The persistent runs also logged Windows destination-list errors, blocked extension downloads and occasional GPUI window hit-testing borrow errors. The test windows remained responsive. These diagnostics predate AI removal.

### Regression tests

`cargo test --locked -p zed --bin zed test_disable_ai` passed all three matching tests (keybinding filtering, menu updates with a malformed keymap and crash regression). The other 150 tests were filtered out. Initial sandbox compilation failed to download WebRTC, then succeeded with network access. No test failures were observed in this subset.

### Dependency inventory

Locked offline Cargo metadata covered 248 packages. The Windows default-feature `zed` normal/build tree contains 44 of 48 candidates. A dash means absent from that tree. Callers are direct workspace manifest declarations across targets, including dev dependencies and optional edges marked (?). No direct build dependency on a listed candidate was found. The table records the pre-removal state.

For each row, detach callers outside this table first, then delete the package with its AI-only consumers. Apply these exceptions before deletion:

- Separate AI fields from settings_content and cloud_api_types. Keep shared settings, transport and serialization behavior. Trace settings_content → language_model_core → cloud_llm_client and cloud_api_types → zeta_prompt even in headless builds.
- Keep ordinary language tools, sidebar, title bar, Git editing, workspace and terminal behavior. Remove the agent-specific portions in those callers. Preserve unrelated project and extension operations when detaching context_server.
- Check aws_http_client, streaming_diff and web_search for shared behavior at removal time. Their present callers indicate AI use. Move any still-needed generic behavior before deleting them.
- Following required normal manifest edges without target filtering finds zero candidates from cli, five from remote_server (agent_skills, context_server, language_model_core, cloud_llm_client, zeta_prompt) and two from collab (cloud_llm_client, zeta_prompt). Dev edges add more. Repeat target-specific checks before shipping.
- Remove the model-search benchmark and [launcher](script/bench-agent-model-search) together. The benchmark includes production code by path. Update [xtask workspace rules](tooling/xtask/src/workspace.rs), visual-tests features and prediction examples. A name scan found no explicit candidate-specific workflow or packaging step requiring removal. Generic workspace CI and packaging still need rerunning.

<details>
<summary>All 48 removal candidates and their direct callers</summary>

| Candidate | Windows zed tree | Direct callers |
| --- | --- | --- |
| acp_thread | yes | acp_tools, agent, agent (dev), agent_servers, agent_servers (dev), agent_ui, agent_ui (dev), eval_cli, remote_server (dev), sidebar, sidebar (dev), zed |
| acp_tools | yes | zed |
| agent | yes | agent_ui, agent_ui (dev), benchmarks (dev), eval_cli, remote_server (dev), settings_ui, sidebar, sidebar (dev), zed |
| agent_servers | yes | acp_tools, agent, agent (dev), agent_ui, agent_ui (dev), remote_server (dev), zed (?) |
| agent_settings | yes | acp_thread, agent, agent_ui, benchmarks (dev), git_ui, language_model_selector, settings_ui, sidebar, terminal_view, title_bar, workspace, zed |
| agent_skills | yes | agent, agent_ui, prompt_store, remote_server, settings_ui, zed |
| agent_ui | yes | acp_tools, eval_cli, sidebar, sidebar (dev), zed, zed (dev) |
| agent_ui_benchmarks | — | — |
| ai_onboarding | yes | agent_ui, edit_prediction, language_models |
| anthropic | yes | copilot_chat, edit_prediction_cli, language_models, language_models_cloud, opencode |
| aws_http_client | yes | language_models |
| bedrock | yes | language_models |
| cloud_llm_client | yes | agent, client, cloud_api_types, edit_prediction, edit_prediction (dev), edit_prediction_cli, edit_prediction_ui, language_model_core, language_models (?), language_models (dev), language_models_cloud, web_search, web_search_providers |
| codestral | yes | edit_prediction_ui, settings_ui, zed |
| context_server | yes | agent, agent (dev), agent_ui, project, project (dev), settings_ui |
| copilot | yes | copilot_ui, edit_prediction, edit_prediction_ui, edit_prediction_ui (dev), settings_ui, zed |
| copilot_chat | yes | copilot, copilot_ui, language_models, zed |
| copilot_ui | yes | edit_prediction, edit_prediction_ui, language_models, settings_ui, zed |
| deepseek | yes | language_models |
| edit_prediction | yes | codestral, edit_prediction_cli, edit_prediction_ui, language_tools, settings_ui, zed |
| edit_prediction_cli | — | — |
| edit_prediction_context | yes | edit_prediction, edit_prediction_cli |
| edit_prediction_metrics | yes | edit_prediction, edit_prediction_cli |
| edit_prediction_types | yes | codestral, copilot, edit_prediction, edit_prediction_ui, editor |
| edit_prediction_ui | yes | settings_ui, zed |
| eval_cli | — | — |
| eval_utils | — | agent (dev) |
| google_ai | yes | language_models, language_models_cloud, opencode |
| language_model | yes | acp_thread, agent, agent (dev), agent_servers, agent_settings, agent_ui, agent_ui (dev), ai_onboarding, benchmarks (dev), codestral, collab (dev), copilot_chat, edit_prediction, edit_prediction (dev), edit_prediction_cli, edit_prediction_ui (dev), eval_cli, git_ui, git_ui (dev), language_model_selector, language_models, language_models (dev), language_models_cloud, language_models_cloud (dev), openai_subscribed, remote_server (dev), settings_ui, sidebar, sidebar (dev), web_search_providers, x_ai_subscribed, zed |
| language_model_core | yes | anthropic, google_ai, language_model, llama_cpp, lmstudio, open_ai, open_router, opencode, settings_content |
| language_model_selector | yes | agent_ui, git_ui |
| language_models | yes | agent (dev), edit_prediction_cli, eval_cli, settings_ui (dev), zed |
| language_models_cloud | yes | language_models |
| llama_cpp | yes | language_models |
| lmstudio | yes | language_models |
| mistral | yes | language_models |
| ollama | yes | edit_prediction, language_models |
| open_ai | yes | edit_prediction, edit_prediction_cli, language_models, language_models_cloud, open_router, openai_subscribed, opencode, x_ai_subscribed |
| open_router | yes | language_models |
| openai_subscribed | yes | language_models |
| opencode | yes | language_models |
| prompt_store | yes | agent, agent_ui, benchmarks (dev), git_ui |
| streaming_diff | yes | agent |
| web_search | yes | agent, web_search_providers, zed |
| web_search_providers | yes | zed |
| x_ai | yes | language_models, x_ai_subscribed |
| x_ai_subscribed | yes | language_models |
| zeta_prompt | yes | cloud_api_types, cloud_llm_client (?), codestral, edit_prediction, edit_prediction_cli, edit_prediction_context, edit_prediction_metrics, edit_prediction_ui |

</details>
