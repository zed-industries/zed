use crate::{NpmCommandKind, PermissionDescription};
use semver::VersionReq;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeBinaryPath;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallNpmPackages {
    pub directory: PathBuf,
    pub packages: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestNpmPackageVersion {
    pub package: String,
    pub requirement: Option<VersionReq>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunNpmSubcommand {
    pub directory: Option<PathBuf>,
    pub subcommand: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalNpmRoot {
    pub executable: PathBuf,
    pub directory: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NpmVersion {
    pub node: PathBuf,
    pub npm: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", content = "arguments", rename_all = "snake_case")]
pub enum ResourceCommand {
    NodeBinaryPath(NodeBinaryPath),
    InstallNpmPackages(InstallNpmPackages),
    LatestNpmPackageVersion(LatestNpmPackageVersion),
    RunNpmSubcommand(RunNpmSubcommand),
    GlobalNpmRoot(GlobalNpmRoot),
    NpmVersion(NpmVersion),
}

impl ResourceCommand {
    pub fn kind(&self) -> NpmCommandKind {
        match self {
            Self::NodeBinaryPath(_) => NpmCommandKind::BinaryPath,
            Self::InstallNpmPackages(_) => NpmCommandKind::Install,
            Self::LatestNpmPackageVersion(_) => NpmCommandKind::LatestVersion,
            Self::GlobalNpmRoot(_) => NpmCommandKind::GlobalRoot,
            Self::NpmVersion(_) => NpmCommandKind::Version,
            Self::RunNpmSubcommand(command) if command.subcommand == "install" => {
                NpmCommandKind::Install
            }
            Self::RunNpmSubcommand(_) => NpmCommandKind::Run,
        }
    }

    pub fn description(&self) -> PermissionDescription {
        match self {
            Self::GlobalNpmRoot(command) => PermissionDescription::default()
                .emphasis("find globally installed npm packages")
                .text(" with ")
                .code(format!("{} root -g", command.executable.display()))
                .text(" in ")
                .code(command.directory.display().to_string()),
            Self::NpmVersion(command) => PermissionDescription::default()
                .emphasis("validate the bundled npm runtime")
                .text(" with ")
                .code(format!(
                    "{} {} --version",
                    command.node.display(),
                    command.npm.display()
                )),
            Self::NodeBinaryPath(_) => {
                PermissionDescription::default().emphasis("get the Node.js executable path")
            }
            Self::LatestNpmPackageVersion(command) => {
                let description = PermissionDescription::default()
                    .emphasis("query the npm registry")
                    .text(" for the latest version of ")
                    .code(&command.package);
                match &command.requirement {
                    Some(requirement) => {
                        description.text(" matching ").code(requirement.to_string())
                    }
                    None => description,
                }
            }
            Self::InstallNpmPackages(command) => {
                let mut description = PermissionDescription::default()
                    .emphasis("install npm packages")
                    .text(" ");
                for (index, (name, version)) in command.packages.iter().enumerate() {
                    if index > 0 {
                        description = description.text(", ");
                    }
                    description = description.code(format!("{name}@{version}"));
                }
                description
                    .text(" in ")
                    .code(command.directory.display().to_string())
            }
            Self::RunNpmSubcommand(command) => {
                let mut description = PermissionDescription::default()
                    .emphasis("run npm")
                    .text(" ")
                    .code(&command.subcommand);
                for argument in &command.args {
                    description = description.text(" ").code(argument);
                }
                if let Some(directory) = &command.directory {
                    description = description
                        .text(" in ")
                        .code(directory.display().to_string());
                }
                description
            }
        }
    }
}
