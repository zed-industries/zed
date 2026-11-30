use anyhow::bail;
use collections::HashMap;
use serde::{Deserialize, Serialize};
use util::ResultExt;

use crate::{EnvVariableReplacer, TaskTemplate, TaskTemplates, VariableName};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct TaskOptions {
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
struct VsCodeTaskDefinition {
    label: String,
    command: Option<Command>,
    other_attributes: HashMap<String, serde_json_lenient::Value>,
    options: Option<TaskOptions>,
}

impl<'de> serde::Deserialize<'de> for VsCodeTaskDefinition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TaskHelper {
            #[serde(default)]
            label: Option<String>,
            #[serde(flatten)]
            command: Option<Command>,
            #[serde(flatten)]
            other_attributes: HashMap<String, serde_json_lenient::Value>,
            options: Option<TaskOptions>,
        }

        let helper = TaskHelper::deserialize(deserializer)?;

        let label = helper
            .label
            .unwrap_or_else(|| generate_label(&helper.command));

        Ok(VsCodeTaskDefinition {
            label,
            command: helper.command,
            other_attributes: helper.other_attributes,
            options: helper.options,
        })
    }
}

#[derive(Clone, Deserialize, PartialEq, Debug)]
#[serde(tag = "type")]
#[serde(rename_all = "camelCase")]
enum Command {
    Npm {
        script: String,
        path: Option<String>,
    },
    Shell {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Gulp {
        task: String,
    },
}

fn generate_label(command: &Option<Command>) -> String {
    match command {
        Some(Command::Npm { script, .. }) => format!("npm: {}", script),
        Some(Command::Gulp { task }) => format!("gulp: {}", task),
        Some(Command::Shell { command, .. }) => {
            if command.trim().is_empty() {
                "shell".to_string()
            } else {
                command.clone()
            }
        }
        None => "Untitled Task".to_string(),
    }
}

#[derive(Serialize)]
struct ConvertedVsCodeTask {
    #[serde(flatten)]
    template: TaskTemplate,
    #[serde(rename = "isBackground", skip_serializing_if = "std::ops::Not::not")]
    is_background: bool,
}

impl VsCodeTaskDefinition {
    fn into_zed_format(
        self,
        replacer: &EnvVariableReplacer,
    ) -> anyhow::Result<Option<ConvertedVsCodeTask>> {
        if self.other_attributes.contains_key("dependsOn") {
            log::warn!(
                "Skipping deserializing of a task `{}` with the unsupported `dependsOn` key",
                self.label
            );
            return Ok(None);
        }
        // `type` might not be set in e.g. tasks that use `dependsOn`; we still want to deserialize the whole object though (hence command is an Option),
        // as that way we can provide more specific description of why deserialization failed.
        // E.g. if the command is missing due to `dependsOn` presence, we can check other_attributes first before doing this (and provide nice error message)
        // catch-all if on value.command presence.
        let Some(command) = self.command else {
            bail!("Missing `type` field in task");
        };

        let (command, args, cwd) = match command {
            Command::Npm { script, path } => (
                "npm".to_owned(),
                vec!["run".to_string(), script],
                path.map(|path| {
                    format!("{}/{}", VariableName::WorktreeRoot.template_value(), path)
                }),
            ),
            Command::Shell { command, args } => (command, args, None),
            Command::Gulp { task } => ("gulp".to_owned(), vec![task], None),
        };
        // Per VSC docs, only `command`, `args` and `options` support variable substitution.
        let command = replacer.replace(&command);
        let args = args.into_iter().map(|arg| replacer.replace(&arg)).collect();
        let mut template = TaskTemplate {
            label: self.label,
            command,
            args,
            cwd: cwd.map(|cwd| replacer.replace(&cwd)),
            ..TaskTemplate::default()
        };
        if let Some(options) = self.options {
            if let Some(cwd) = options.cwd {
                template.cwd = Some(replacer.replace(&cwd));
            }
            template.env = options.env;
        }
        let is_background = matches!(
            self.other_attributes.get("isBackground"),
            Some(serde_json_lenient::Value::Bool(true))
        );
        Ok(Some(ConvertedVsCodeTask {
            template,
            is_background,
        }))
    }
}

/// [`VsCodeTaskFile`] is a superset of Code's task definition format.
#[derive(Debug, Deserialize, PartialEq)]
pub struct VsCodeTaskFile {
    tasks: Vec<VsCodeTaskDefinition>,
}

impl VsCodeTaskFile {
    fn into_zed_tasks(self) -> impl Iterator<Item = ConvertedVsCodeTask> {
        let replacer = EnvVariableReplacer::new(HashMap::from_iter([
            (
                "workspaceFolder".to_owned(),
                VariableName::WorktreeRoot.to_string(),
            ),
            ("file".to_owned(), VariableName::File.to_string()),
            ("lineNumber".to_owned(), VariableName::Row.to_string()),
            (
                "selectedText".to_owned(),
                VariableName::SelectedText.to_string(),
            ),
        ]));
        self.tasks.into_iter().filter_map(move |vscode_definition| {
            vscode_definition
                .into_zed_format(&replacer)
                .log_err()
                .flatten()
        })
    }
}

impl TaskTemplates {
    pub fn serialize_vscode_file(file: VsCodeTaskFile) -> serde_json::Result<String> {
        serde_json::to_string(&file.into_zed_tasks().collect::<Vec<_>>())
    }
}

impl TryFrom<VsCodeTaskFile> for TaskTemplates {
    type Error = anyhow::Error;

    fn try_from(value: VsCodeTaskFile) -> Result<Self, Self::Error> {
        Ok(Self(
            value.into_zed_tasks().map(|task| task.template).collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::{
        TaskTemplate, TaskTemplates, VsCodeTaskFile,
        vscode_format::{Command, VsCodeTaskDefinition},
    };

    use super::{EnvVariableReplacer, generate_label};

    fn compare_without_other_attributes(lhs: VsCodeTaskDefinition, rhs: VsCodeTaskDefinition) {
        assert_eq!(
            VsCodeTaskDefinition {
                other_attributes: Default::default(),
                ..lhs
            },
            VsCodeTaskDefinition {
                other_attributes: Default::default(),
                ..rhs
            },
        );
    }

    #[test]
    fn test_variable_substitution() {
        let replacer = EnvVariableReplacer::new(Default::default());
        assert_eq!(replacer.replace("Food"), "Food");
        // Unknown variables are left in tact.
        assert_eq!(
            replacer.replace("$PATH is an environment variable"),
            "$PATH is an environment variable"
        );
        assert_eq!(replacer.replace("${PATH}"), "${PATH}");
        assert_eq!(replacer.replace("${PATH:food}"), "${PATH:food}");
        // And now, the actual replacing
        let replacer = EnvVariableReplacer::new(HashMap::from_iter([(
            "PATH".to_owned(),
            "ZED_PATH".to_owned(),
        )]));
        assert_eq!(replacer.replace("Food"), "Food");
        assert_eq!(
            replacer.replace("$PATH is an environment variable"),
            "${ZED_PATH} is an environment variable"
        );
        assert_eq!(replacer.replace("${PATH}"), "${ZED_PATH}");
        assert_eq!(replacer.replace("${PATH:food}"), "${ZED_PATH:food}");
    }

    #[test]
    fn can_deserialize_gulp_tasks() {
        const GULP_TASKS: &str = include_str!("../test_data/tasks-gulp.json");
        let vscode_definitions: VsCodeTaskFile = serde_json_lenient::from_str(GULP_TASKS).unwrap();

        let expected = vec![VsCodeTaskDefinition {
            label: "gulp: build tests".to_string(),
            command: Some(Command::Gulp {
                task: "build".to_string(),
            }),
            other_attributes: Default::default(),
            options: None,
        }];

        assert_eq!(vscode_definitions.tasks.len(), expected.len());
        vscode_definitions
            .tasks
            .iter()
            .zip(expected)
            .for_each(|(lhs, rhs)| compare_without_other_attributes(lhs.clone(), rhs));

        let expected = vec![TaskTemplate {
            label: "gulp: build tests".to_string(),
            command: "gulp".to_string(),
            args: vec!["build".to_string()],
            ..Default::default()
        }];

        let tasks: TaskTemplates = vscode_definitions.try_into().unwrap();
        assert_eq!(tasks.0, expected);
    }

    #[test]
    fn can_deserialize_npm_tasks() {
        const NPM_TASKS: &str = include_str!("../test_data/tasks-npm.json");
        let vscode_definitions: VsCodeTaskFile = serde_json_lenient::from_str(NPM_TASKS).unwrap();

        let expected = vec![
            VsCodeTaskDefinition {
                label: "With env".to_string(),
                command: Some(Command::Npm {
                    script: "build".to_string(),
                    path: None,
                }),
                other_attributes: Default::default(),
                options: Some(super::TaskOptions {
                    cwd: None,
                    env: HashMap::from_iter([("NODE_ENV".to_string(), "production".to_string())]),
                }),
            },
            VsCodeTaskDefinition {
                label: "With path".to_string(),
                command: Some(Command::Npm {
                    script: "build".to_string(),
                    path: Some("packages/components".to_string()),
                }),
                other_attributes: Default::default(),
                options: None,
            },
            VsCodeTaskDefinition {
                label: "With cwd".to_string(),
                command: Some(Command::Npm {
                    script: "build".to_string(),
                    path: None,
                }),
                other_attributes: Default::default(),
                options: Some(super::TaskOptions {
                    cwd: Some("${workspaceFolder}/packages/app".to_string()),
                    env: Default::default(),
                }),
            },
            VsCodeTaskDefinition {
                label: "With path and cwd".to_string(),
                command: Some(Command::Npm {
                    script: "build".to_string(),
                    path: Some("packages/components".to_string()),
                }),
                other_attributes: Default::default(),
                options: Some(super::TaskOptions {
                    cwd: Some("${workspaceFolder}/packages/app".to_string()),
                    env: Default::default(),
                }),
            },
        ];

        assert_eq!(vscode_definitions.tasks.len(), expected.len());
        vscode_definitions
            .tasks
            .iter()
            .zip(expected)
            .for_each(|(lhs, rhs)| compare_without_other_attributes(lhs.clone(), rhs));

        let expected = vec![
            TaskTemplate {
                label: "With env".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "build".to_string()],
                env: HashMap::from_iter([("NODE_ENV".to_string(), "production".to_string())]),
                ..Default::default()
            },
            TaskTemplate {
                label: "With path".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "build".to_string()],
                cwd: Some("$ZED_WORKTREE_ROOT/packages/components".to_string()),
                ..Default::default()
            },
            TaskTemplate {
                label: "With cwd".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "build".to_string()],
                cwd: Some("${ZED_WORKTREE_ROOT}/packages/app".to_string()),
                ..Default::default()
            },
            TaskTemplate {
                label: "With path and cwd".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "build".to_string()],
                cwd: Some("${ZED_WORKTREE_ROOT}/packages/app".to_string()),
                ..Default::default()
            },
        ];
        let tasks: TaskTemplates = vscode_definitions.try_into().unwrap();
        assert_eq!(tasks.0, expected);
    }

    #[test]
    fn can_deserialize_shell_tasks() {
        const SHELL_TASKS: &str = include_str!("../test_data/tasks-shell.json");
        let vscode_definitions: VsCodeTaskFile = serde_json_lenient::from_str(SHELL_TASKS).unwrap();
        let expected = vec![
            VsCodeTaskDefinition {
                label: "Without args".to_string(),
                command: Some(Command::Shell {
                    command: "cargo build --package rust-analyzer".to_string(),
                    args: Default::default(),
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "With args".to_string(),
                command: Some(Command::Shell {
                    command: "node".to_string(),
                    args: vec![
                        "${workspaceFolder}/node_modules/typescript/lib/tsc.js".to_string(),
                        "--build".to_string(),
                        "${workspaceFolder}/src".to_string(),
                        "--watch".to_string(),
                    ],
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Ignored task without type".to_string(),
                command: None,
                options: None,
                other_attributes: Default::default(),
            },
        ];
        assert_eq!(vscode_definitions.tasks.len(), expected.len());
        vscode_definitions
            .tasks
            .iter()
            .zip(expected)
            .for_each(|(lhs, rhs)| compare_without_other_attributes(lhs.clone(), rhs));
        let expected = vec![
            TaskTemplate {
                label: "Without args".to_string(),
                command: "cargo build --package rust-analyzer".to_string(),
                ..Default::default()
            },
            TaskTemplate {
                label: "With args".to_string(),
                command: "node".to_string(),
                args: vec![
                    "${ZED_WORKTREE_ROOT}/node_modules/typescript/lib/tsc.js".to_string(),
                    "--build".to_string(),
                    "${ZED_WORKTREE_ROOT}/src".to_string(),
                    "--watch".to_string(),
                ],
                ..Default::default()
            },
        ];
        let tasks: TaskTemplates = vscode_definitions.try_into().unwrap();
        assert_eq!(tasks.0, expected);
    }

    #[test]
    fn can_deserialize_rust_analyzer_tasks() {
        const RUST_ANALYZER_TASKS: &str = include_str!("../test_data/rust-analyzer.json");
        let vscode_definitions: VsCodeTaskFile =
            serde_json_lenient::from_str(RUST_ANALYZER_TASKS).unwrap();
        let expected = vec![
            VsCodeTaskDefinition {
                label: "Build Extension in Background".to_string(),
                command: Some(Command::Npm {
                    script: "watch".to_string(),
                    path: Some("editors/code/".to_string()),
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Build Extension".to_string(),
                command: Some(Command::Npm {
                    script: "build".to_string(),
                    path: Some("editors/code/".to_string()),
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Build Server".to_string(),
                command: Some(Command::Shell {
                    command: "cargo build --package rust-analyzer".to_string(),
                    args: Default::default(),
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Build Server (Release)".to_string(),
                command: Some(Command::Shell {
                    command: "cargo build --release --package rust-analyzer".to_string(),
                    args: Default::default(),
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Pretest".to_string(),
                command: Some(Command::Npm {
                    script: "pretest".to_string(),
                    path: Some("editors/code/".to_string()),
                }),
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Build Server and Extension".to_string(),
                command: None,
                options: None,
                other_attributes: Default::default(),
            },
            VsCodeTaskDefinition {
                label: "Build Server (Release) and Extension".to_string(),
                command: None,
                options: None,
                other_attributes: Default::default(),
            },
        ];
        assert_eq!(vscode_definitions.tasks.len(), expected.len());
        vscode_definitions
            .tasks
            .iter()
            .zip(expected)
            .for_each(|(lhs, rhs)| compare_without_other_attributes(lhs.clone(), rhs));
        let expected = vec![
            TaskTemplate {
                label: "Build Extension in Background".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "watch".to_string()],
                cwd: Some("$ZED_WORKTREE_ROOT/editors/code/".to_string()),
                ..Default::default()
            },
            TaskTemplate {
                label: "Build Extension".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "build".to_string()],
                cwd: Some("$ZED_WORKTREE_ROOT/editors/code/".to_string()),
                ..Default::default()
            },
            TaskTemplate {
                label: "Build Server".to_string(),
                command: "cargo build --package rust-analyzer".to_string(),
                ..Default::default()
            },
            TaskTemplate {
                label: "Build Server (Release)".to_string(),
                command: "cargo build --release --package rust-analyzer".to_string(),
                ..Default::default()
            },
            TaskTemplate {
                label: "Pretest".to_string(),
                command: "npm".to_string(),
                args: vec!["run".to_string(), "pretest".to_string()],
                cwd: Some("$ZED_WORKTREE_ROOT/editors/code/".to_string()),
                ..Default::default()
            },
        ];
        let tasks: TaskTemplates = vscode_definitions.try_into().unwrap();
        assert_eq!(tasks.0, expected);
    }

    #[test]
    fn serializes_only_boolean_true_as_background() -> anyhow::Result<()> {
        for (attribute, expected_marker) in [
            ("", None),
            (r#", "isBackground": false"#, None),
            (r#", "isBackground": "true""#, None),
            (
                r#", "isBackground": true"#,
                Some(serde_json::Value::Bool(true)),
            ),
        ] {
            let file = format!(
                r#"{{"tasks": [{{"type": "shell", "command": "echo hello"{attribute}}}]}}"#
            );
            let templates =
                TaskTemplates::try_from(serde_json_lenient::from_str::<VsCodeTaskFile>(&file)?)?;
            let serialized =
                TaskTemplates::serialize_vscode_file(serde_json_lenient::from_str(&file)?)?;
            let [row] = serde_json::from_str::<[serde_json::Value; 1]>(&serialized)?;

            assert_eq!(
                row.get("isBackground"),
                expected_marker.as_ref(),
                "{attribute}",
            );
            assert_eq!(
                TaskTemplates(vec![serde_json::from_value::<TaskTemplate>(row)?]),
                templates,
            );
        }
        Ok(())
    }

    #[test]
    fn foreground_tasks_serialize_unchanged() -> anyhow::Result<()> {
        const NPM_TASKS: &str = include_str!("../test_data/tasks-npm.json");
        let templates =
            TaskTemplates::try_from(serde_json_lenient::from_str::<VsCodeTaskFile>(NPM_TASKS)?)?;
        let serialized =
            TaskTemplates::serialize_vscode_file(serde_json_lenient::from_str(NPM_TASKS)?)?;

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serialized)?,
            serde_json::to_value(&templates)?,
        );
        assert_eq!(serialized, serde_json::to_string(&templates)?);
        Ok(())
    }

    #[test]
    fn can_deserialize_tasks_without_labels() {
        const TASKS_WITHOUT_LABELS: &str = include_str!("../test_data/tasks-without-labels.json");
        let vscode_definitions: VsCodeTaskFile =
            serde_json_lenient::from_str(TASKS_WITHOUT_LABELS).unwrap();

        assert_eq!(vscode_definitions.tasks.len(), 4);
        assert_eq!(vscode_definitions.tasks[0].label, "npm: start");
        assert_eq!(vscode_definitions.tasks[1].label, "Explicit Label");
        assert_eq!(vscode_definitions.tasks[2].label, "gulp: build");
        assert_eq!(vscode_definitions.tasks[3].label, "echo hello");
    }

    #[test]
    fn test_generate_label() {
        assert_eq!(
            generate_label(&Some(Command::Npm {
                script: "start".to_string(),
                path: None,
            })),
            "npm: start"
        );
        assert_eq!(
            generate_label(&Some(Command::Gulp {
                task: "build".to_string()
            })),
            "gulp: build"
        );
        assert_eq!(
            generate_label(&Some(Command::Shell {
                command: "echo hello".to_string(),
                args: vec![]
            })),
            "echo hello"
        );
        assert_eq!(
            generate_label(&Some(Command::Shell {
                command: "cargo build --release".to_string(),
                args: vec![]
            })),
            "cargo build --release"
        );
        assert_eq!(
            generate_label(&Some(Command::Shell {
                command: "  ".to_string(),
                args: vec![]
            })),
            "shell"
        );
        assert_eq!(
            generate_label(&Some(Command::Shell {
                command: "".to_string(),
                args: vec![]
            })),
            "shell"
        );
        assert_eq!(generate_label(&None), "Untitled Task");
    }
}
