use anyhow::{Context as _, Result};
use async_trait::async_trait;
use chrono::{DateTime, Local};
use collections::HashMap;
use futures::future::join_all;
use gpui::{App, AppContext, AsyncApp, Entity, Task};
use itertools::Itertools as _;
use language::language_settings::LanguageSettings;
use language::{
    Anchor, Buffer, BufferSnapshot, ContextLocation, ContextProvider, File, LanguageName,
    LanguageToolchainStore, LspAdapter, LspAdapterDelegate, LspInstaller, Toolchain,
};
use lsp::{CodeActionKind, LanguageServerBinary, LanguageServerName, Uri};
use managed_resources::ManagedResourceStore;
use node_runtime::VersionStrategy;
use project::{Fs, lsp_store::language_server_settings};
use semver::{Version, VersionReq};
use serde_json::{Value, json};
use smol::lock::RwLock;
use std::{
    borrow::Cow,
    ffi::OsString,
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use task::{TaskTemplate, TaskTemplates, VariableName};
use util::rel_path::RelPath;
use util::{ResultExt, maybe};

use crate::{PackageJson, PackageJsonData};

pub(crate) struct TypeScriptContextProvider {
    fs: Arc<dyn Fs>,
    last_package_json: PackageJsonContents,
}

const TYPESCRIPT_RUNNER_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_RUNNER"));

const TYPESCRIPT_JEST_TEST_NAME_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_JEST_TEST_NAME"));

const TYPESCRIPT_VITEST_TEST_NAME_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_VITEST_TEST_NAME"));

const TYPESCRIPT_JEST_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_JEST_PACKAGE_PATH"));

const TYPESCRIPT_MOCHA_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_MOCHA_PACKAGE_PATH"));

const TYPESCRIPT_VITEST_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_VITEST_PACKAGE_PATH"));

const TYPESCRIPT_PLAYWRIGHT_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_PLAYWRIGHT_PACKAGE_PATH"));

const TYPESCRIPT_PLAYWRIGHT_TEST_FILTER_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_PLAYWRIGHT_TEST_FILTER"));

const TYPESCRIPT_PLAYWRIGHT_RUNNABLE_KIND_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_PLAYWRIGHT_RUNNABLE_KIND"));

const TYPESCRIPT_JASMINE_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_JASMINE_PACKAGE_PATH"));

const TYPESCRIPT_BUN_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_BUN_PACKAGE_PATH"));

const TYPESCRIPT_BUN_TEST_NAME_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_BUN_TEST_NAME"));

const TYPESCRIPT_NODE_PACKAGE_PATH_VARIABLE: VariableName =
    VariableName::Custom(Cow::Borrowed("TYPESCRIPT_NODE_PACKAGE_PATH"));

#[derive(Clone, Debug, Default)]
struct PackageJsonContents(Arc<RwLock<HashMap<PathBuf, PackageJson>>>);

impl PackageJsonData {
    fn fill_task_templates(&self, task_templates: &mut TaskTemplates, prefer_playwright: bool) {
        let has_playwright = self.playwright_package_path.is_some();
        if !prefer_playwright || !has_playwright {
            self.fill_other_test_task_templates(task_templates);
        }
        if has_playwright {
            let playwright = TaskTemplate {
                label: format!(
                    "playwright {} {}",
                    TYPESCRIPT_PLAYWRIGHT_RUNNABLE_KIND_VARIABLE.template_value(),
                    VariableName::Symbol.template_value(),
                ),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "playwright".to_owned(),
                    "test".to_owned(),
                    TYPESCRIPT_PLAYWRIGHT_TEST_FILTER_VARIABLE.template_value_with_whitespace(),
                ],
                tags: vec!["ts-test".into(), "js-test".into(), "tsx-test".into()],
                cwd: Some(TYPESCRIPT_PLAYWRIGHT_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            };
            let mut with_browser = playwright.clone();
            with_browser.label.push_str(" (with browser)");
            with_browser.args.push("--headed".to_owned());
            task_templates.0.extend([playwright, with_browser]);
        }
        self.fill_script_task_templates(task_templates);
    }

    fn fill_other_test_task_templates(&self, task_templates: &mut TaskTemplates) {
        if self.jest_package_path.is_some() {
            task_templates.0.push(TaskTemplate {
                label: "jest file test".to_owned(),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "jest".to_owned(),
                    "--runInBand".to_owned(),
                    VariableName::File.template_value(),
                ],
                cwd: Some(TYPESCRIPT_JEST_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
            task_templates.0.push(TaskTemplate {
                label: format!("jest test {}", VariableName::Symbol.template_value()),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "jest".to_owned(),
                    "--runInBand".to_owned(),
                    "--testNamePattern".to_owned(),
                    format!(
                        "\"{}\"",
                        TYPESCRIPT_JEST_TEST_NAME_VARIABLE.template_value()
                    ),
                    VariableName::File.template_value(),
                ],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_JEST_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
        }

        if self.vitest_package_path.is_some() {
            task_templates.0.push(TaskTemplate {
                label: format!("{} file test", "vitest".to_owned()),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "vitest".to_owned(),
                    "run".to_owned(),
                    "--no-file-parallelism".to_owned(),
                    VariableName::File.template_value(),
                ],
                cwd: Some(TYPESCRIPT_VITEST_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
            task_templates.0.push(TaskTemplate {
                label: format!(
                    "{} test {}",
                    "vitest".to_owned(),
                    VariableName::Symbol.template_value(),
                ),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "vitest".to_owned(),
                    "run".to_owned(),
                    "--no-file-parallelism".to_owned(),
                    "--testNamePattern".to_owned(),
                    format!(
                        "\"{}\"",
                        TYPESCRIPT_VITEST_TEST_NAME_VARIABLE.template_value()
                    ),
                    VariableName::File.template_value(),
                ],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_VITEST_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
        }

        if self.mocha_package_path.is_some() {
            task_templates.0.push(TaskTemplate {
                label: format!("{} file test", "mocha".to_owned()),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "mocha".to_owned(),
                    VariableName::File.template_value(),
                ],
                cwd: Some(TYPESCRIPT_MOCHA_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
            task_templates.0.push(TaskTemplate {
                label: format!(
                    "{} test {}",
                    "mocha".to_owned(),
                    VariableName::Symbol.template_value(),
                ),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "mocha".to_owned(),
                    "--grep".to_owned(),
                    format!("\"{}\"", VariableName::Symbol.template_value()),
                    VariableName::File.template_value(),
                ],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_MOCHA_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
        }

        if self.jasmine_package_path.is_some() {
            task_templates.0.push(TaskTemplate {
                label: format!("{} file test", "jasmine".to_owned()),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "jasmine".to_owned(),
                    VariableName::File.template_value(),
                ],
                cwd: Some(TYPESCRIPT_JASMINE_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
            task_templates.0.push(TaskTemplate {
                label: format!(
                    "{} test {}",
                    "jasmine".to_owned(),
                    VariableName::Symbol.template_value(),
                ),
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec![
                    "exec".to_owned(),
                    "--".to_owned(),
                    "jasmine".to_owned(),
                    format!("--filter={}", VariableName::Symbol.template_value()),
                    VariableName::File.template_value(),
                ],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_JASMINE_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
        }

        if self.bun_package_path.is_some() {
            task_templates.0.push(TaskTemplate {
                label: format!("{} file test", "bun test".to_owned()),
                command: "bun".to_owned(),
                args: vec!["test".to_owned(), VariableName::File.template_value()],
                cwd: Some(TYPESCRIPT_BUN_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
            task_templates.0.push(TaskTemplate {
                label: format!("bun test {}", VariableName::Symbol.template_value(),),
                command: "bun".to_owned(),
                args: vec![
                    "test".to_owned(),
                    "--test-name-pattern".to_owned(),
                    format!("\"{}\"", TYPESCRIPT_BUN_TEST_NAME_VARIABLE.template_value()),
                    VariableName::File.template_value(),
                ],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_BUN_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
        }

        if self.node_package_path.is_some() {
            task_templates.0.push(TaskTemplate {
                label: format!("{} file test", "node test".to_owned()),
                command: "node".to_owned(),
                args: vec!["--test".to_owned(), VariableName::File.template_value()],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_NODE_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
            task_templates.0.push(TaskTemplate {
                label: format!("node test {}", VariableName::Symbol.template_value()),
                command: "node".to_owned(),
                args: vec![
                    "--test".to_owned(),
                    "--test-name-pattern".to_owned(),
                    format!("\"{}\"", VariableName::Symbol.template_value()),
                    VariableName::File.template_value(),
                ],
                tags: vec![
                    "ts-test".to_owned(),
                    "js-test".to_owned(),
                    "tsx-test".to_owned(),
                ],
                cwd: Some(TYPESCRIPT_NODE_PACKAGE_PATH_VARIABLE.template_value()),
                ..TaskTemplate::default()
            });
        }
    }

    fn fill_script_task_templates(&self, task_templates: &mut TaskTemplates) {
        let script_name_counts: HashMap<_, usize> =
            self.scripts
                .iter()
                .fold(HashMap::default(), |mut acc, (_, script)| {
                    *acc.entry(script).or_default() += 1;
                    acc
                });
        for (path, script) in &self.scripts {
            let label = if script_name_counts.get(script).copied().unwrap_or_default() > 1
                && let Some(parent) = path.parent().and_then(|parent| parent.file_name())
            {
                let parent = parent.to_string_lossy();
                format!("{parent}/package.json > {script}")
            } else {
                format!("package.json > {script}")
            };
            task_templates.0.push(TaskTemplate {
                label,
                command: TYPESCRIPT_RUNNER_VARIABLE.template_value(),
                args: vec!["run".to_owned(), script.to_owned()],
                tags: vec!["package-script".into()],
                cwd: Some(
                    path.parent()
                        .unwrap_or(Path::new("/"))
                        .to_string_lossy()
                        .to_string(),
                ),
                ..TaskTemplate::default()
            });
        }
    }
}

impl TypeScriptContextProvider {
    pub fn new(fs: Arc<dyn Fs>) -> Self {
        Self {
            fs,
            last_package_json: PackageJsonContents::default(),
        }
    }

    fn combined_package_json_data(
        &self,
        fs: Arc<dyn Fs>,
        worktree_root: &Path,
        file_relative_path: &RelPath,
        cx: &App,
    ) -> Task<anyhow::Result<PackageJsonData>> {
        let new_json_data = file_relative_path
            .ancestors()
            .map(|path| worktree_root.join(path.as_std_path()))
            .map(|parent_path| {
                self.package_json_data(&parent_path, self.last_package_json.clone(), fs.clone(), cx)
            })
            .collect::<Vec<_>>();

        cx.background_spawn(async move {
            let mut package_json_data = PackageJsonData::default();
            for new_data in join_all(new_json_data).await.into_iter().flatten() {
                package_json_data.merge(new_data);
            }
            Ok(package_json_data)
        })
    }

    fn package_json_data(
        &self,
        directory_path: &Path,
        existing_package_json: PackageJsonContents,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) -> Task<anyhow::Result<PackageJsonData>> {
        let package_json_path = directory_path.join("package.json");
        let metadata_check_fs = fs.clone();
        cx.background_spawn(async move {
            let metadata = metadata_check_fs
                .metadata(&package_json_path)
                .await
                .with_context(|| format!("getting metadata for {package_json_path:?}"))?
                .with_context(|| format!("missing FS metadata for {package_json_path:?}"))?;
            let mtime = DateTime::<Local>::from(metadata.mtime.timestamp_for_user());
            let existing_data = {
                let contents = existing_package_json.0.read().await;
                contents
                    .get(&package_json_path)
                    .filter(|package_json| package_json.mtime == mtime)
                    .map(|package_json| package_json.data.clone())
            };
            match existing_data {
                Some(existing_data) => Ok(existing_data),
                None => {
                    let package_json_string =
                        fs.load(&package_json_path).await.with_context(|| {
                            format!("loading package.json from {package_json_path:?}")
                        })?;
                    let package_json: HashMap<String, serde_json_lenient::Value> =
                        serde_json_lenient::from_str(&package_json_string).with_context(|| {
                            format!("parsing package.json from {package_json_path:?}")
                        })?;
                    let new_data =
                        PackageJsonData::new(package_json_path.as_path().into(), package_json);
                    {
                        let mut contents = existing_package_json.0.write().await;
                        contents.insert(
                            package_json_path,
                            PackageJson {
                                mtime,
                                data: new_data.clone(),
                            },
                        );
                    }
                    Ok(new_data)
                }
            }
        })
    }
}

async fn detect_package_manager(
    worktree_root: PathBuf,
    fs: Arc<dyn Fs>,
    package_json_data: Option<PackageJsonData>,
) -> &'static str {
    if let Some(package_json_data) = package_json_data
        && let Some(package_manager) = package_json_data.package_manager
    {
        return package_manager;
    }
    if fs.is_file(&worktree_root.join("pnpm-lock.yaml")).await {
        return "pnpm";
    }
    if fs.is_file(&worktree_root.join("yarn.lock")).await {
        return "yarn";
    }
    "npm"
}

fn playwright_runnable_context(
    buffer: &BufferSnapshot,
    range: Range<Anchor>,
    file: &str,
) -> Option<(&'static str, String)> {
    let call = std::iter::successors(buffer.syntax_ancestor(range), |node| node.parent())
        .find(|node| node.kind() == "call_expression")?;
    let line = call.start_position().row + 1;
    let is_suite = std::iter::successors(call.child_by_field_name("function"), |function| {
        function.child_by_field_name("object")
    })
    .any(|function| {
        let name = function.child_by_field_name("property").unwrap_or(function);
        buffer.chars_for_range(name.byte_range()).eq("describe".chars())
    });
    let kind = if is_suite { "suite" } else { "test" };

    // Playwright expects a file regex. Encode punctuation that could also be interpreted by the shell.
    let mut pattern = String::new();
    for unit in file.encode_utf16() {
        match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() || b" /:_-".contains(&byte) => {
                pattern.push(char::from(byte));
            }
            _ => pattern.push_str(&format!(r"\u{unit:04x}")),
        }
    }
    Some((kind, format!("/^{pattern}$/:{line}")))
}

impl ContextProvider for TypeScriptContextProvider {
    fn associated_tasks(
        &self,
        buffer: Option<Entity<Buffer>>,
        cx: &App,
    ) -> Task<Option<TaskTemplates>> {
        let prefer_playwright = buffer.as_ref().is_some_and(|buffer| {
            LanguageSettings::for_buffer(buffer.read(cx), cx)
                .tasks
                .variables
                .get("TEST_RUNNER")
                .is_some_and(|runner| runner == "playwright")
        });
        let file = buffer.and_then(|buffer| buffer.read(cx).file());
        let Some(file) = project::File::from_dyn(file).cloned() else {
            return Task::ready(None);
        };
        let Some(worktree_root) = file.worktree.read(cx).root_dir() else {
            return Task::ready(None);
        };
        let file_relative_path = file.path().clone();
        let package_json_data = self.combined_package_json_data(
            self.fs.clone(),
            &worktree_root,
            &file_relative_path,
            cx,
        );

        cx.background_spawn(async move {
            let mut task_templates = TaskTemplates(Vec::new());
            task_templates.0.push(TaskTemplate {
                label: format!(
                    "execute selection {}",
                    VariableName::SelectedText.template_value()
                ),
                command: "node".to_owned(),
                args: vec![
                    "-e".to_owned(),
                    format!("\"{}\"", VariableName::SelectedText.template_value()),
                ],
                ..TaskTemplate::default()
            });

            match package_json_data.await {
                Ok(package_json) => {
                    package_json.fill_task_templates(&mut task_templates, prefer_playwright);
                }
                Err(e) => {
                    log::error!(
                        "Failed to read package.json for worktree {file_relative_path:?}: {e:#}"
                    );
                }
            }

            Some(task_templates)
        })
    }

    fn build_context(
        &self,
        current_vars: &task::TaskVariables,
        location: ContextLocation<'_>,
        _project_env: Option<HashMap<String, String>>,
        _toolchains: Arc<dyn LanguageToolchainStore>,
        cx: &mut App,
    ) -> Task<Result<task::TaskVariables>> {
        let mut vars = task::TaskVariables::default();

        if let Some(symbol) = current_vars.get(&VariableName::Symbol) {
            vars.insert(
                TYPESCRIPT_JEST_TEST_NAME_VARIABLE,
                replace_test_name_parameters(symbol),
            );
            vars.insert(
                TYPESCRIPT_VITEST_TEST_NAME_VARIABLE,
                replace_test_name_parameters(symbol),
            );
            vars.insert(
                TYPESCRIPT_BUN_TEST_NAME_VARIABLE,
                replace_test_name_parameters(symbol),
            );
        }
        let buffer = location.file_location.buffer.read(cx);
        let file_path = buffer.file().map(|file| file.path());
        if current_vars.get(&VariableName::Symbol).is_some()
            && let Some(file) = current_vars.get(&VariableName::File)
            && let Some((kind, filter)) = playwright_runnable_context(
                &buffer.snapshot(),
                location.file_location.range.clone(),
                file,
            )
        {
            vars.insert(TYPESCRIPT_PLAYWRIGHT_RUNNABLE_KIND_VARIABLE, kind.to_owned());
            vars.insert(TYPESCRIPT_PLAYWRIGHT_TEST_FILTER_VARIABLE, filter);
        }

        let args = location.worktree_root.zip(location.fs).zip(file_path).map(
            |((worktree_root, fs), file_path)| {
                (
                    self.combined_package_json_data(fs.clone(), &worktree_root, file_path, cx),
                    worktree_root,
                    fs,
                )
            },
        );
        cx.background_spawn(async move {
            if let Some((task, worktree_root, fs)) = args {
                let package_json_data = task.await.log_err();
                vars.insert(
                    TYPESCRIPT_RUNNER_VARIABLE,
                    detect_package_manager(worktree_root, fs, package_json_data.clone())
                        .await
                        .to_owned(),
                );

                if let Some(package_json_data) = package_json_data {
                    if let Some(path) = package_json_data.jest_package_path {
                        vars.insert(
                            TYPESCRIPT_JEST_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .to_string(),
                        );
                    }

                    if let Some(path) = package_json_data.mocha_package_path {
                        vars.insert(
                            TYPESCRIPT_MOCHA_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .to_string(),
                        );
                    }

                    if let Some(path) = package_json_data.vitest_package_path {
                        vars.insert(
                            TYPESCRIPT_VITEST_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .to_string(),
                        );
                    }

                    if let Some(path) = package_json_data.playwright_package_path {
                        vars.insert(
                            TYPESCRIPT_PLAYWRIGHT_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }

                    if let Some(path) = package_json_data.jasmine_package_path {
                        vars.insert(
                            TYPESCRIPT_JASMINE_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .to_string(),
                        );
                    }

                    if let Some(path) = package_json_data.bun_package_path {
                        vars.insert(
                            TYPESCRIPT_BUN_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .to_string(),
                        );
                    }

                    if let Some(path) = package_json_data.node_package_path {
                        vars.insert(
                            TYPESCRIPT_NODE_PACKAGE_PATH_VARIABLE,
                            path.parent()
                                .unwrap_or(Path::new(""))
                                .to_string_lossy()
                                .to_string(),
                        );
                    }
                }
            }
            Ok(vars)
        })
    }
}

fn typescript_server_binary_arguments(server_path: &Path) -> Vec<OsString> {
    vec![server_path.into(), "--stdio".into()]
}

fn replace_test_name_parameters(test_name: &str) -> String {
    static PATTERN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(\$([A-Za-z0-9_\.]+|[\#])|%[psdifjo#\$%])").unwrap());
    PATTERN.split(test_name).map(regex::escape).join("(.+?)")
}

static TYPESCRIPT_VERSION_REQ: LazyLock<VersionReq> =
    LazyLock::new(|| VersionReq::parse("^6").expect("Failed to parse TypeScript version req"));

pub struct TypeScriptLspAdapter {
    fs: Arc<dyn Fs>,
    node: Entity<ManagedResourceStore>,
}

impl TypeScriptLspAdapter {
    const OLD_SERVER_PATH: &str = "node_modules/typescript-language-server/lib/cli.js";
    const NEW_SERVER_PATH: &str = "node_modules/typescript-language-server/lib/cli.mjs";

    const PACKAGE_NAME: &str = "typescript";
    const SERVER_PACKAGE_NAME: &str = "typescript-language-server";

    const SERVER_NAME: LanguageServerName =
        LanguageServerName::new_static(Self::SERVER_PACKAGE_NAME);

    pub fn new(node: Entity<ManagedResourceStore>, fs: Arc<dyn Fs>) -> Self {
        TypeScriptLspAdapter { fs, node }
    }

    async fn tsdk_path(&self, adapter: &Arc<dyn LspAdapterDelegate>) -> Option<&'static str> {
        let is_yarn = adapter
            .read_text_file(
                RelPath::from_unix_str(".yarn/sdks/typescript/lib/typescript.js").unwrap(),
            )
            .await
            .is_ok();

        let tsdk_path = if is_yarn {
            ".yarn/sdks/typescript/lib"
        } else {
            "node_modules/typescript/lib"
        };

        // typescript-language-server doesn't support TypeScript 7+, which no longer
        // ships `tsserver.js`.
        if self
            .fs
            .is_file(
                &adapter
                    .worktree_root_path()
                    .join(tsdk_path)
                    .join("tsserver.js"),
            )
            .await
        {
            Some(tsdk_path)
        } else {
            None
        }
    }
}

pub struct TypeScriptVersions {
    typescript_version: Version,
    server_version: Version,
}

impl LspInstaller for TypeScriptLspAdapter {
    type BinaryVersion = TypeScriptVersions;

    async fn fetch_latest_server_version(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        cx: &mut AsyncApp,
    ) -> Result<Self::BinaryVersion> {
        let node = crate::npm::NpmInstaller::new(
            &self.node,
            self,
            delegate.status_source_id(),
            cx.clone(),
        );
        Ok(TypeScriptVersions {
            typescript_version: node
                .npm_package_latest_version_with_requirement(
                    Self::PACKAGE_NAME,
                    Some(&TYPESCRIPT_VERSION_REQ),
                )
                .await?,
            server_version: node
                .npm_package_latest_version(Self::SERVER_PACKAGE_NAME)
                .await?,
        })
    }

    fn check_if_version_installed(
        &self,
        version: &Self::BinaryVersion,
        container_dir: &PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<Option<LanguageServerBinary>>> + use<> {
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);
        let typescript_version = version.typescript_version.clone();
        let server_version = version.server_version.clone();
        let container_dir = container_dir.clone();

        async move {
            let server_path = container_dir.join(Self::NEW_SERVER_PATH);

            // Pin rather than Latest so an unusable TypeScript 7.x install gets downgraded.
            if node
                .should_install_npm_package(
                    Self::PACKAGE_NAME,
                    &server_path,
                    &container_dir,
                    VersionStrategy::Pin(&typescript_version),
                )
                .await?
            {
                return Ok(None);
            }

            if node
                .should_install_npm_package(
                    Self::SERVER_PACKAGE_NAME,
                    &server_path,
                    &container_dir,
                    VersionStrategy::Latest(&server_version),
                )
                .await?
            {
                return Ok(None);
            }

            Ok(Some(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: typescript_server_binary_arguments(&server_path),
            }))
        }
    }

    fn fetch_server_binary(
        &self,
        latest_version: Self::BinaryVersion,
        container_dir: PathBuf,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let node = crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx);

        async move {
            let server_path = container_dir.join(Self::NEW_SERVER_PATH);
            let typescript_version = latest_version.typescript_version.to_string();

            node.npm_install_packages(
                &container_dir,
                &[
                    (Self::PACKAGE_NAME, typescript_version.as_str()),
                    (Self::SERVER_PACKAGE_NAME, "latest"),
                ],
            )
            .await?;

            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: typescript_server_binary_arguments(&server_path),
            })
        }
    }

    async fn cached_server_binary(
        &self,
        container_dir: PathBuf,
        delegate: &dyn LspAdapterDelegate,
        cx: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        get_cached_ts_server_binary(
            container_dir,
            &crate::npm::NpmInstaller::new(&self.node, self, delegate.status_source_id(), cx),
        )
        .await
    }
}

#[async_trait(?Send)]
impl LspAdapter for TypeScriptLspAdapter {
    fn name(&self) -> LanguageServerName {
        Self::SERVER_NAME
    }

    fn code_action_kinds(&self) -> Option<Vec<CodeActionKind>> {
        Some(vec![
            CodeActionKind::QUICKFIX,
            CodeActionKind::REFACTOR,
            CodeActionKind::REFACTOR_EXTRACT,
            CodeActionKind::SOURCE,
        ])
    }

    async fn label_for_completion(
        &self,
        item: &lsp::CompletionItem,
        language: &Arc<language::Language>,
    ) -> Option<language::CodeLabel> {
        use lsp::CompletionItemKind as Kind;
        let label_len = item.label.len();
        let grammar = language.grammar()?;
        let highlight_id = match item.kind? {
            Kind::CLASS | Kind::INTERFACE | Kind::ENUM => grammar.highlight_id_for_name("type"),
            Kind::CONSTRUCTOR => grammar.highlight_id_for_name("type"),
            Kind::CONSTANT => grammar.highlight_id_for_name("constant"),
            Kind::FUNCTION | Kind::METHOD => grammar.highlight_id_for_name("function"),
            Kind::PROPERTY | Kind::FIELD => grammar.highlight_id_for_name("property"),
            Kind::VARIABLE => grammar.highlight_id_for_name("variable"),
            _ => None,
        }?;

        let text = if let Some(description) = item
            .label_details
            .as_ref()
            .and_then(|label_details| label_details.description.as_ref())
        {
            format!("{} {}", item.label, description)
        } else if let Some(detail) = &item.detail {
            format!("{} {}", item.label, detail)
        } else {
            item.label.clone()
        };
        Some(language::CodeLabel::filtered(
            text,
            label_len,
            item.filter_text.as_deref(),
            vec![(0..label_len, highlight_id)],
        ))
    }

    async fn initialization_options(
        self: Arc<Self>,
        adapter: &Arc<dyn LspAdapterDelegate>,
        _: &mut AsyncApp,
    ) -> Result<Option<serde_json::Value>> {
        let tsdk_path = self.tsdk_path(adapter).await;
        Ok(Some(json!({
            "provideFormatter": true,
            "hostInfo": "zed",
            "tsserver": {
                "path": tsdk_path,
            },
            "preferences": {
                "includeInlayParameterNameHints": "all",
                "includeInlayParameterNameHintsWhenArgumentMatchesName": true,
                "includeInlayFunctionParameterTypeHints": true,
                "includeInlayVariableTypeHints": true,
                "includeInlayVariableTypeHintsWhenTypeMatchesName": true,
                "includeInlayPropertyDeclarationTypeHints": true,
                "includeInlayFunctionLikeReturnTypeHints": true,
                "includeInlayEnumMemberValueHints": true,
            }
        })))
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let override_options = cx.update(|cx| {
            language_server_settings(delegate.as_ref(), &Self::SERVER_NAME, cx)
                .and_then(|s| s.settings.clone())
        });
        if let Some(options) = override_options {
            return Ok(options);
        }
        Ok(json!({
            "completions": {
              "completeFunctionCalls": true
            }
        }))
    }

    fn language_ids(&self) -> HashMap<LanguageName, String> {
        HashMap::from_iter([
            (LanguageName::new_static("TypeScript"), "typescript".into()),
            (LanguageName::new_static("JavaScript"), "javascript".into()),
            (LanguageName::new_static("TSX"), "typescriptreact".into()),
        ])
    }

    fn is_opt_in_for(&self, language: &LanguageName) -> bool {
        matches!(language.as_ref(), "TypeScript" | "JavaScript" | "TSX")
    }
}

async fn get_cached_ts_server_binary(
    container_dir: PathBuf,
    node: &crate::npm::NpmInstaller,
) -> Option<LanguageServerBinary> {
    maybe!(async {
        let old_server_path = container_dir.join(TypeScriptLspAdapter::OLD_SERVER_PATH);
        let new_server_path = container_dir.join(TypeScriptLspAdapter::NEW_SERVER_PATH);
        if new_server_path.exists() {
            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: typescript_server_binary_arguments(&new_server_path),
            })
        } else if old_server_path.exists() {
            Ok(LanguageServerBinary {
                path: node.binary_path().await?,
                env: None,
                arguments: typescript_server_binary_arguments(&old_server_path),
            })
        } else {
            anyhow::bail!("missing executable in directory {container_dir:?}")
        }
    })
    .await
    .log_err()
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use gpui::{AppContext as _, BackgroundExecutor, Hsla, TestAppContext};
    use language::{ContextProvider, Location};
    use project::{FakeFs, Project};
    use rope::Rope;
    use serde_json::json;
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    use task::{TaskTemplates, TaskVariables};
    use theme::SyntaxTheme;
    use unindent::Unindent;
    use util::{
        path,
        rel_path::{RelPath, rel_path},
    };

    use crate::typescript::{
        PackageJsonData, TypeScriptContextProvider, replace_test_name_parameters,
    };

    #[test]
    fn test_class_instantiation_highlighting() {
        let source = Rope::from("class Dog {}\nconst dog = new Dog();");
        let theme = SyntaxTheme::new_test([("type", Hsla::blue()), ("type.class", Hsla::green())]);

        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
            crate::language("javascript", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            language.set_theme(&theme);
            let class_highlight = language
                .grammar()
                .and_then(|grammar| grammar.highlight_id_for_name("type.class"))
                .expect("type.class highlight should be defined");

            assert_eq!(
                language
                    .highlight_text(&source, 0..source.len())
                    .collect::<Vec<_>>(),
                vec![(6..9, class_highlight), (29..32, class_highlight)],
                "{} class instantiations should use the type.class highlight",
                language.name()
            );
        }
    }

    #[test]
    fn test_builtin_type_highlighting() {
        let source = Rope::from(
            "class B { add(): this { return this; } }\nfunction log(): void { void 0; }",
        );
        let theme =
            SyntaxTheme::new_test([("keyword", Hsla::red()), ("type.builtin", Hsla::blue())]);

        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            language.set_theme(&theme);
            let grammar = language.grammar().expect("grammar should be loaded");
            let builtin_highlight = grammar
                .highlight_id_for_name("type.builtin")
                .expect("type.builtin highlight should be defined");
            let keyword_highlight = grammar
                .highlight_id_for_name("keyword")
                .expect("keyword highlight should be defined");

            let highlights = language
                .highlight_text(&source, 0..source.len())
                .collect::<Vec<_>>();

            for expected in [
                (17..21, builtin_highlight),
                (57..61, builtin_highlight),
                (64..68, keyword_highlight),
            ] {
                assert!(
                    highlights.contains(&expected),
                    "{}: expected {expected:?} in {highlights:?}",
                    language.name()
                );
            }
        }
    }

    #[test]
    fn test_type_and_arrow_function_highlight_boundaries() {
        let source = Rope::from(
            "const value:  number = 1;\nconst identity = (input: number): number => { return input; };",
        );
        let theme = SyntaxTheme::new_test([("type", Hsla::blue()), ("function", Hsla::red())]);

        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            language.set_theme(&theme);
            let grammar = language.grammar().expect("grammar should be loaded");
            let type_highlight = grammar
                .highlight_id_for_name("type")
                .expect("type highlight should be defined");
            let function_highlight = grammar
                .highlight_id_for_name("function")
                .expect("function highlight should be defined");

            assert_eq!(
                language
                    .highlight_text(&source, 0..source.len())
                    .collect::<Vec<_>>(),
                vec![
                    (14..20, type_highlight),
                    (32..40, function_highlight),
                    (51..57, type_highlight),
                    (60..66, type_highlight),
                ],
                "{} highlights should exclude annotation whitespace and the arrow body",
                language.name()
            );
        }
    }

    #[gpui::test]
    async fn test_outline(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
            function a() {
              // local variables are included
              let a1 = 1;
              // all functions are included
              async function a2() {}
            }
            // top-level variables are included
            let b: C
            function getB() {}
            // exported variables are included
            export const d = e;
        "#
            .unindent();

            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));
            assert_eq!(
                outline
                    .items
                    .iter()
                    .map(|item| (item.text.as_str(), item.depth))
                    .collect::<Vec<_>>(),
                &[
                    ("function a()", 0),
                    ("let a1", 1),
                    ("async function a2()", 1),
                    ("let b", 0),
                    ("function getB()", 0),
                    ("const d", 0),
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_outline_with_destructuring(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
            // Top-level destructuring
            const { a1, a2 } = a;
            const [b1, b2] = b;

            // Defaults and rest
            const [c1 = 1, , c2, ...rest1] = c;
            const { d1, d2: e1, f1 = 2, g1: h1 = 3, ...rest2 } = d;

            function processData() {
              // Nested object destructuring
              const { c1, c2 } = c;
              // Nested array destructuring
              const [d1, d2, d3] = d;
              // Destructuring with renaming
              const { f1: g1 } = f;
              // With defaults
              const [x = 10, y] = xy;
            }

            class DataHandler {
              method() {
                // Destructuring in class method
                const { a1, a2 } = a;
                const [b1, ...b2] = b;
              }
            }
        "#
            .unindent();

            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));
            assert_eq!(
                outline
                    .items
                    .iter()
                    .map(|item| (item.text.as_str(), item.depth))
                    .collect::<Vec<_>>(),
                &[
                    ("const a1", 0),
                    ("const a2", 0),
                    ("const b1", 0),
                    ("const b2", 0),
                    ("const c1", 0),
                    ("const c2", 0),
                    ("const rest1", 0),
                    ("const d1", 0),
                    ("const e1", 0),
                    ("const h1", 0),
                    ("const rest2", 0),
                    ("function processData()", 0),
                    ("const c1", 1),
                    ("const c2", 1),
                    ("const d1", 1),
                    ("const d2", 1),
                    ("const d3", 1),
                    ("const g1", 1),
                    ("const x", 1),
                    ("const y", 1),
                    ("class DataHandler", 0),
                    ("method()", 1),
                    ("const a1", 2),
                    ("const a2", 2),
                    ("const b1", 2),
                    ("const b2", 2),
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_outline_with_object_properties(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
            // Object with function properties
            const o = { m() {}, async n() {}, g: function* () {}, h: () => {}, k: function () {} };

            // Object with primitive properties
            const p = { p1: 1, p2: "hello", p3: true };

            // Nested objects
            const q = {
                r: {
                    // won't be included due to one-level depth limit
                    s: 1
                },
                t: 2
            };

            function getData() {
                const local = { x: 1, y: 2 };
                return local;
            }
        "#
            .unindent();

            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            cx.run_until_parked();
            let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));
            assert_eq!(
                outline
                    .items
                    .iter()
                    .map(|item| (item.text.as_str(), item.depth))
                    .collect::<Vec<_>>(),
                &[
                    ("const o", 0),
                    ("m()", 1),
                    ("async n()", 1),
                    ("g", 1),
                    ("h", 1),
                    ("k", 1),
                    ("const p", 0),
                    ("p1", 1),
                    ("p2", 1),
                    ("p3", 1),
                    ("const q", 0),
                    ("r", 1),
                    ("s", 2),
                    ("t", 1),
                    ("function getData()", 0),
                    ("const local", 1),
                    ("x", 2),
                    ("y", 2),
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_outline_with_nested_object_methods(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
            crate::language("javascript", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
            // Reproduction from https://github.com/zed-industries/zed/issues/48711
            const a = {
              p01: '01',
              fn01: () => {},
              fn02() {},
              deep: {
                subFn01: () => {},
                subFn02() {},
                subP03: '03',
                deep2: {
                  subFn01: () => {},
                  subFn02() {},
                  subP03: '03',
                },
              },
            };

            // Edge case: async methods in nested objects
            const b = {
              async topAsync() {},
              nested: { async nestedAsync() {} },
            };

            // Edge case: object literal in function argument
            foo({ bar() {}, inner: { baz() {} } });
        "#
            .unindent();

            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            cx.run_until_parked();
            let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));

            let items: Vec<_> = outline
                .items
                .iter()
                .map(|item| (item.text.as_str(), item.depth))
                .collect();

            assert_eq!(
                items,
                &[
                    ("const a", 0),
                    ("p01", 1),
                    ("fn01", 1),
                    ("fn02()", 1),
                    ("deep", 1),
                    ("subFn01", 2),
                    ("subFn02()", 2),
                    ("subP03", 2),
                    ("deep2", 2),
                    ("subFn01", 3),
                    ("subFn02()", 3),
                    ("subP03", 3),
                    ("const b", 0),
                    ("async topAsync()", 1),
                    ("nested", 1),
                    ("async nestedAsync()", 2),
                    ("bar()", 0),
                    ("inner", 0),
                    ("baz()", 1),
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_outline_with_complex_nested_objects(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
            crate::language("javascript", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
            const config = {
              init() {},
              destroy() {},
              api: {
                baseUrl: "x",
                fetchData() {},
                async submitForm() {},
                errorHandler() {},
              },
              features: {
                auth: {
                  login() {},
                  logout() {},
                  refreshToken() {},
                },
                cache: {
                  get() {},
                  set() {},
                  invalidate() {},
                },
              },
              watch: {
                value() {},
              },
              computed: {
                fullName() {},
                displayValue() {},
              },
            };

            registerPlugin({
              name: "my-plugin",
              setup() {},
              teardown() {},
              hooks: {
                beforeMount() {},
                mounted() {},
                beforeUnmount() {},
              },
            });

            export const store = {
              state: {},
              mutations: {
                setUser() {},
                clearUser() {},
              },
              actions: {
                async fetchUser() {},
                logout() {},
              },
              getters: {
                currentUser() {},
                isAuthenticated() {},
              },
            };

            function registerPlugin(_plugin: unknown) {}
        "#
            .unindent();

            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            cx.run_until_parked();
            let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));

            let items: Vec<_> = outline
                .items
                .iter()
                .map(|item| (item.text.as_str(), item.depth))
                .collect();

            assert_eq!(
                items,
                &[
                    ("const config", 0),
                    ("init()", 1),
                    ("destroy()", 1),
                    ("api", 1),
                    ("baseUrl", 2),
                    ("fetchData()", 2),
                    ("async submitForm()", 2),
                    ("errorHandler()", 2),
                    ("features", 1),
                    ("auth", 2),
                    ("login()", 3),
                    ("logout()", 3),
                    ("refreshToken()", 3),
                    ("cache", 2),
                    ("get()", 3),
                    ("set()", 3),
                    ("invalidate()", 3),
                    ("watch", 1),
                    ("value()", 2),
                    ("computed", 1),
                    ("fullName()", 2),
                    ("displayValue()", 2),
                    ("name", 0),
                    ("setup()", 0),
                    ("teardown()", 0),
                    ("hooks", 0),
                    ("beforeMount()", 1),
                    ("mounted()", 1),
                    ("beforeUnmount()", 1),
                    ("const store", 0),
                    ("state", 1),
                    ("mutations", 1),
                    ("setUser()", 2),
                    ("clearUser()", 2),
                    ("actions", 1),
                    ("async fetchUser()", 2),
                    ("logout()", 2),
                    ("getters", 1),
                    ("currentUser()", 2),
                    ("isAuthenticated()", 2),
                    ("function registerPlugin( )", 0),
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_outline_with_computed_property_names(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
            // Symbols as object keys
            const sym = Symbol("test");
            const obj1 = {
                [sym]: 1,
                [Symbol("inline")]: 2,
                normalKey: 3
            };

            // Enums as object keys
            enum Color { Red, Blue, Green }

            const obj2 = {
                [Color.Red]: "red value",
                [Color.Blue]: "blue value",
                regularProp: "normal"
            };

            // Mixed computed properties
            const key = "dynamic";
            const obj3 = {
                [key]: 1,
                ["string" + "concat"]: 2,
                [1 + 1]: 3,
                static: 4
            };

            // Nested objects with computed properties
            const obj4 = {
                [sym]: {
                    nested: 1
                },
                regular: {
                    [key]: 2
                }
            };
        "#
            .unindent();

            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));
            assert_eq!(
                outline
                    .items
                    .iter()
                    .map(|item| (item.text.as_str(), item.depth))
                    .collect::<Vec<_>>(),
                &[
                    ("const sym", 0),
                    ("const obj1", 0),
                    ("[sym]", 1),
                    ("[Symbol(\"inline\")]", 1),
                    ("normalKey", 1),
                    ("enum Color", 0),
                    ("const obj2", 0),
                    ("[Color.Red]", 1),
                    ("[Color.Blue]", 1),
                    ("regularProp", 1),
                    ("const key", 0),
                    ("const obj3", 0),
                    ("[key]", 1),
                    ("[\"string\" + \"concat\"]", 1),
                    ("[1 + 1]", 1),
                    ("static", 1),
                    ("const obj4", 0),
                    ("[sym]", 1),
                    ("nested", 2),
                    ("regular", 1),
                    ("[key]", 2),
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_generator_function_outline(cx: &mut TestAppContext) {
        let language = crate::language("javascript", tree_sitter_typescript::LANGUAGE_TSX.into());

        let text = r#"
            function normalFunction() {
                console.log("normal");
            }

            function* simpleGenerator() {
                yield 1;
                yield 2;
            }

            async function* asyncGenerator() {
                yield await Promise.resolve(1);
            }

            function* generatorWithParams(start, end) {
                for (let i = start; i <= end; i++) {
                    yield i;
                }
            }

            class TestClass {
                *methodGenerator() {
                    yield "method";
                }

                async *asyncMethodGenerator() {
                    yield "async method";
                }
            }
        "#
        .unindent();

        let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
        let outline = buffer.read_with(cx, |buffer, _| buffer.snapshot().outline(None));
        assert_eq!(
            outline
                .items
                .iter()
                .map(|item| (item.text.as_str(), item.depth))
                .collect::<Vec<_>>(),
            &[
                ("function normalFunction()", 0),
                ("function* simpleGenerator()", 0),
                ("async function* asyncGenerator()", 0),
                ("function* generatorWithParams( )", 0),
                ("class TestClass", 0),
                ("*methodGenerator()", 1),
                ("async *asyncMethodGenerator()", 1),
            ]
        );
    }

    #[gpui::test]
    async fn test_conditional_test_wrappers(cx: &mut TestAppContext) {
        for language in [
            crate::language(
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            crate::language("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
            crate::language("javascript", tree_sitter_typescript::LANGUAGE_TSX.into()),
        ] {
            let text = r#"
                it.runIf(true)("runIf test", () => {
                    true;
                });

                it.skipIf(false)("skipIf test", () => {
                    true;
                });

                test.runIf(true)("runIf test 2", () => {
                    true;
                });

                test.skipIf(false)("skipIf test 2", () => {
                    true;
                });

                describe.runIf(true)("runIf describe", () => {
                    it("inner test", () => {
                        true;
                    });
                });

                describe.skipIf(false)("skipIf describe", () => {
                    it("inner test 2", () => {
                        true;
                    });
                });

                it.todoIf(false)("todoIf test", () => {
                    true;
                });

                it.if(true)("if test", () => {
                    true;
                });

                test.todoIf(false)("todoIf test 2", () => {
                    true;
                });

                test.if(true)("if test 2", () => {
                    true;
                });

                describe.todoIf(false)("todoIf describe", () => {
                    it("inner todoIf", () => {
                        true;
                    });
                });

                describe.if(true)("if describe", () => {
                    it("inner if", () => {
                        true;
                    });
                });

                test.failing("failing test", () => {
                    true;
                });

                it.failing("failing it", () => {
                    true;
                });

                it.each([1, 2, 3])("each test", () => {
                    true;
                });

                describe.each([1, 2])("each describe", () => {
                    it("inner each", () => {
                        true;
                    });
                });

                it.skip("skip test", () => {
                    true;
                });

                it.only("only test", () => {
                    true;
                });

                it.todo("todo test");
            "#
            .unindent();

            let text_len = text.len();
            let buffer = cx.new(|cx| language::Buffer::local(text, cx).with_language(language, cx));
            cx.executor().run_until_parked();

            let outline = buffer.update(cx, |buffer, _cx| buffer.snapshot().outline(None));
            let outline_names = outline
                .items
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                outline_names,
                [
                    "runIf test",
                    "skipIf test",
                    "runIf test 2",
                    "skipIf test 2",
                    "runIf describe",
                    "it inner test",
                    "skipIf describe",
                    "it inner test 2",
                    "todoIf test",
                    "if test",
                    "todoIf test 2",
                    "if test 2",
                    "todoIf describe",
                    "it inner todoIf",
                    "if describe",
                    "it inner if",
                    "test.failing failing test",
                    "it.failing failing it",
                    "each test",
                    "each describe",
                    "it inner each",
                    "it.skip skip test",
                    "it.only only test",
                    "it.todo todo test",
                ]
            );

            let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());
            let runnable_names = snapshot
                .runnable_ranges(0..text_len)
                .map(|runnable| {
                    snapshot
                        .text_for_range(runnable.run_range)
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                runnable_names,
                [
                    "runIf test",
                    "skipIf test",
                    "runIf test 2",
                    "skipIf test 2",
                    "runIf describe",
                    "inner test",
                    "skipIf describe",
                    "inner test 2",
                    "todoIf test",
                    "if test",
                    "todoIf test 2",
                    "if test 2",
                    "todoIf describe",
                    "inner todoIf",
                    "if describe",
                    "inner if",
                    "failing test",
                    "failing it",
                    "each test",
                    "each describe",
                    "inner each",
                    "skip test",
                    "only test",
                    "todo test",
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_package_json_discovery(executor: BackgroundExecutor, cx: &mut TestAppContext) {
        cx.update(|cx| {
            settings::init(cx);
        });

        let package_json_1 = json!({
            "dependencies": {
                "mocha": "1.0.0",
                "vitest": "1.0.0"
            },
            "scripts": {
                "test": ""
            }
        })
        .to_string();

        let package_json_2 = json!({
            "devDependencies": {
                "vitest": "2.0.0"
            },
            "scripts": {
                "test": ""
            }
        })
        .to_string();

        let fs = FakeFs::new(executor);
        fs.insert_tree(
            path!("/root"),
            json!({
                "package.json": package_json_1,
                "sub": {
                    "package.json": package_json_2,
                    "file.js": "",
                }
            }),
        )
        .await;

        let provider = TypeScriptContextProvider::new(fs.clone());
        let package_json_data = cx
            .update(|cx| {
                provider.combined_package_json_data(
                    fs.clone(),
                    path!("/root").as_ref(),
                    rel_path("sub/file1.js"),
                    cx,
                )
            })
            .await
            .unwrap();
        pretty_assertions::assert_eq!(
            package_json_data,
            PackageJsonData {
                jest_package_path: None,
                mocha_package_path: Some(Path::new(path!("/root/package.json")).into()),
                vitest_package_path: Some(Path::new(path!("/root/sub/package.json")).into()),
                playwright_package_path: None,
                jasmine_package_path: None,
                bun_package_path: None,
                node_package_path: None,
                scripts: [
                    (
                        Path::new(path!("/root/package.json")).into(),
                        "test".to_owned()
                    ),
                    (
                        Path::new(path!("/root/sub/package.json")).into(),
                        "test".to_owned()
                    )
                ]
                .into_iter()
                .collect(),
                package_manager: None,
            }
        );

        let mut task_templates = TaskTemplates::default();
        package_json_data.fill_task_templates(&mut task_templates, false);
        let task_templates = task_templates
            .0
            .into_iter()
            .map(|template| (template.label, template.cwd))
            .collect::<Vec<_>>();
        pretty_assertions::assert_eq!(
            task_templates,
            [
                (
                    "vitest file test".into(),
                    Some("$ZED_CUSTOM_TYPESCRIPT_VITEST_PACKAGE_PATH".into()),
                ),
                (
                    "vitest test $ZED_SYMBOL".into(),
                    Some("$ZED_CUSTOM_TYPESCRIPT_VITEST_PACKAGE_PATH".into()),
                ),
                (
                    "mocha file test".into(),
                    Some("$ZED_CUSTOM_TYPESCRIPT_MOCHA_PACKAGE_PATH".into()),
                ),
                (
                    "mocha test $ZED_SYMBOL".into(),
                    Some("$ZED_CUSTOM_TYPESCRIPT_MOCHA_PACKAGE_PATH".into()),
                ),
                (
                    "root/package.json > test".into(),
                    Some(path!("/root").into())
                ),
                (
                    "sub/package.json > test".into(),
                    Some(path!("/root/sub").into())
                ),
            ]
        );
    }

    #[test]
    fn test_escaping_name() {
        let cases = [
            ("plain test name", "plain test name"),
            ("test name with $param_name", "test name with (.+?)"),
            ("test name with $nested.param.name", "test name with (.+?)"),
            ("test name with $#", "test name with (.+?)"),
            ("test name with $##", "test name with (.+?)\\#"),
            ("test name with %p", "test name with (.+?)"),
            ("test name with %s", "test name with (.+?)"),
            ("test name with %d", "test name with (.+?)"),
            ("test name with %i", "test name with (.+?)"),
            ("test name with %f", "test name with (.+?)"),
            ("test name with %j", "test name with (.+?)"),
            ("test name with %o", "test name with (.+?)"),
            ("test name with %#", "test name with (.+?)"),
            ("test name with %$", "test name with (.+?)"),
            ("test name with %%", "test name with (.+?)"),
            ("test name with %q", "test name with %q"),
            (
                "test name with regex chars .*+?^${}()|[]\\",
                "test name with regex chars \\.\\*\\+\\?\\^\\$\\{\\}\\(\\)\\|\\[\\]\\\\",
            ),
            (
                "test name with multiple $params and %pretty and %b and (.+?)",
                "test name with multiple (.+?) and (.+?)retty and %b and \\(\\.\\+\\?\\)",
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(replace_test_name_parameters(input), expected);
        }
    }

    #[gpui::test]
    async fn test_playwright_runnable_menu_and_project_preference(cx: &mut TestAppContext) {
        cx.update(settings::init);
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/root"));
        let source = r#"import { test } from './fixtures';
test.describe('Checkout', () => {
  test(
    'adds an item to the cart',
    async () => {
      await test.step('step', async () => {});
      await test.step.skip('skipped step', async () => {});
    },
  );
});
"#;
        fs.insert_tree(
            root,
            json!({
                "package.json": json!({
                    "devDependencies": { "@playwright/test": "1.58.0", "vitest": "4.0.0" },
                    "scripts": { "test": "vitest run" },
                }).to_string(),
                "tests": { "smoke [pw].spec.ts": source },
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [root], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(root.join(path!("tests/smoke [pw].spec.ts")), cx)
            })
            .await
            .expect("open Playwright test file");
        let provider = Arc::new(TypeScriptContextProvider::new(fs));
        let language = crate::language(
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        );
        let language = Arc::new(
            Arc::try_unwrap(language)
                .expect("unshared test language")
                .with_context_provider(Some(provider.clone())),
        );
        buffer.update(cx, |buffer, cx| buffer.set_language(Some(language), cx));
        let (worktree_id, runnable_anchors) = buffer.read_with(cx, |buffer, cx| {
            let snapshot = buffer.snapshot();
            let anchors = snapshot
                .runnable_ranges(0..source.len())
                .map(|runnable| snapshot.anchor_after(runnable.run_range.start))
                .collect::<Vec<_>>();
            let worktree_id = buffer.file().expect("project file").worktree_id(cx);
            (worktree_id, anchors)
        });
        let [suite_anchor, test_anchor] = runnable_anchors.as_slice() else {
            panic!("only the suite and the test should be runnable");
        };
        let templates = cx
            .update(|cx| provider.associated_tasks(Some(buffer.clone()), cx))
            .await
            .expect("task templates");
        for (anchor, kind, title, line) in [
            (*suite_anchor, "suite", "Checkout", 2),
            (*test_anchor, "test", "adds an item to the cart", 3),
        ] {
            let location = Location {
                buffer: buffer.clone(),
                range: anchor..anchor,
            };
            let context = project
                .update(cx, |project, cx| {
                    project.task_store().update(cx, |store, cx| {
                        store.task_context_for_location(TaskVariables::default(), location, cx)
                    })
                })
                .await
                .expect("build task context")
                .expect("local project task context");
            let menu = templates
                .0
                .iter()
                .filter(|template| template.tags.iter().any(|tag| tag == "js-test"))
                .filter_map(|template| template.resolve_task("typescript", &context))
                .collect::<Vec<_>>();
            let [vitest, playwright, with_browser] = menu.as_slice() else {
                panic!("expected Vitest and both Playwright run modes");
            };
            assert_eq!(
                playwright.resolved_label,
                format!("playwright {kind} {title}")
            );
            assert_eq!(playwright.resolved.command.as_deref(), Some("npm"));
            assert_eq!(playwright.resolved.cwd.as_deref(), Some(root));
            let (filter, args) = playwright
                .resolved
                .args
                .split_last()
                .expect("Playwright args");
            assert_eq!(args, ["exec", "--", "playwright", "test"]);
            let expected = format!(r#"smoke \u005bpw\u005d\u002espec\u002ets$/:{line}""#);
            assert!(filter.ends_with(expected.as_str()), "{filter}");
            assert_eq!(
                with_browser.resolved_label,
                format!("playwright {kind} {title} (with browser)")
            );
            assert_eq!(with_browser.resolved.command, playwright.resolved.command);
            assert_eq!(with_browser.resolved.cwd, playwright.resolved.cwd);
            let (headed_flag, headed_args) = with_browser
                .resolved
                .args
                .split_last()
                .expect("Playwright headed args");
            assert_eq!(headed_flag, "--headed");
            assert_eq!(headed_args, playwright.resolved.args.as_slice());
            assert_eq!(vitest.resolved_label, format!("vitest test {title}"));
            assert!(vitest.resolved.args.iter().any(|arg| arg == "vitest"));
        }

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_local_settings(
                    worktree_id,
                    LocalSettingsPath::InWorktree(RelPath::empty_arc()),
                    LocalSettingsKind::Settings,
                    Some(r#"{ "tasks": { "variables": { "TEST_RUNNER": "playwright" } } }"#),
                    cx,
                )
                .expect("set the workspace test runner");
        });
        let templates = cx
            .update(|cx| provider.associated_tasks(Some(buffer), cx))
            .await
            .expect("task templates after setting the test runner");
        let runnable_labels = templates
            .0
            .iter()
            .filter(|template| template.tags.iter().any(|tag| tag == "js-test"))
            .map(|template| template.label.as_str())
            .collect::<Vec<_>>();
        let [default_label, with_browser_label] = runnable_labels.as_slice() else {
            panic!("expected only the two Playwright run modes");
        };
        assert!(default_label.starts_with("playwright "));
        assert_eq!(*with_browser_label, format!("{default_label} (with browser)"));
        assert!(
            templates
                .0
                .iter()
                .any(|template| template.label == "package.json > test")
        );
    }

    // The order of test runner tasks is based on inferred user preference:
    // 1. Dedicated test runners (e.g., Jest, Vitest, Mocha, Jasmine) are prioritized.
    // 2. Bun's built-in test runner (`bun test`) comes next.
    // 3. Node.js's built-in test runner (`node --test`) is last.
    // This hierarchy assumes that if a dedicated test framework is installed, it is the
    // preferred testing mechanism. Between runtime-specific options, `bun test` is
    // typically preferred over `node --test` when @types/bun is present.
    #[gpui::test]
    async fn test_task_ordering_with_multiple_test_runners(
        executor: BackgroundExecutor,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            settings::init(cx);
        });

        // Test case with all test runners present
        let package_json_all_runners = json!({
            "devDependencies": {
                "@types/bun": "1.0.0",
                "@types/node": "^20.0.0",
                "jest": "29.0.0",
                "mocha": "10.0.0",
                "vitest": "1.0.0",
                "jasmine": "5.0.0",
            },
            "scripts": {
                "test": "jest"
            }
        })
        .to_string();

        let fs = FakeFs::new(executor);
        fs.insert_tree(
            path!("/root"),
            json!({
                "package.json": package_json_all_runners,
                "file.js": "",
            }),
        )
        .await;

        let provider = TypeScriptContextProvider::new(fs.clone());

        let package_json_data = cx
            .update(|cx| {
                provider.combined_package_json_data(
                    fs.clone(),
                    path!("/root").as_ref(),
                    rel_path("file.js"),
                    cx,
                )
            })
            .await
            .unwrap();

        assert!(package_json_data.jest_package_path.is_some());
        assert!(package_json_data.mocha_package_path.is_some());
        assert!(package_json_data.vitest_package_path.is_some());
        assert!(package_json_data.jasmine_package_path.is_some());
        assert!(package_json_data.bun_package_path.is_some());
        assert!(package_json_data.node_package_path.is_some());

        let mut task_templates = TaskTemplates::default();
        package_json_data.fill_task_templates(&mut task_templates, false);

        let test_tasks: Vec<_> = task_templates
            .0
            .iter()
            .filter(|template| {
                template.tags.contains(&"ts-test".to_owned())
                    || template.tags.contains(&"js-test".to_owned())
            })
            .map(|template| &template.label)
            .collect();

        let node_test_index = test_tasks
            .iter()
            .position(|label| label.contains("node test"));
        let jest_test_index = test_tasks.iter().position(|label| label.contains("jest"));
        let bun_test_index = test_tasks
            .iter()
            .position(|label| label.contains("bun test"));

        assert!(
            node_test_index.is_some(),
            "Node test tasks should be present"
        );
        assert!(
            jest_test_index.is_some(),
            "Jest test tasks should be present"
        );
        assert!(bun_test_index.is_some(), "Bun test tasks should be present");

        assert!(
            jest_test_index.unwrap() < bun_test_index.unwrap(),
            "Jest should come before Bun"
        );
        assert!(
            bun_test_index.unwrap() < node_test_index.unwrap(),
            "Bun should come before Node"
        );
    }
}
