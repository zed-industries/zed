use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use guppy::graph::{PackageGraph, PackageMetadata};
use serde::{Deserialize, Serialize};

use super::{
    publish_plan::PublishPlanEntry,
    registry::{CheckedCrate, PublishState},
};
use crate::tasks::workflows::GitSha;

#[derive(Serialize, Deserialize)]
pub(super) struct Release {
    pub(super) version: semver::Version,
    pub(super) repositories: Vec<RepositoryRelease>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct RepositoryRelease {
    pub(super) repository: String,
    pub(super) revision: String,
    upstream: Option<String>,
    pub(super) crates: Vec<CrateRelease>,
    pub(super) dependencies: BTreeMap<PathBuf, BTreeMap<String, DependencyEdit>>,
    #[serde(skip)]
    prerequisites: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct CrateRelease {
    pub(super) original_name: String,
    pub(super) name: String,
    pub(super) manifest: PathBuf,
    pub(super) first_publish: bool,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct DependencyEdit {
    pub(super) original_name: String,
    pub(super) name: String,
    pub(super) same_repository: bool,
}

#[derive(Clone, Copy, Serialize)]
struct RepositoryMatrixEntry<'a> {
    repository: &'a str,
    repo: &'a str,
    revision: &'a str,
    upstream: Option<&'a str>,
    tag: &'a str,
    branch: &'a str,
}

#[derive(Serialize)]
struct CrateMatrixEntry<'a> {
    #[serde(flatten)]
    repository: RepositoryMatrixEntry<'a>,
    name: &'a str,
    manifest: &'a Path,
    pub(super) first_publish: bool,
    prepare_ref: bool,
    publish_wait_seconds: u32,
    runner: &'static str,
    publish_args: &'static str,
}

impl Release {
    pub(super) fn write_workflow_output(&self, output: &Path) -> Result<()> {
        use std::io::Write as _;

        let gpui_tag = format!("v{}", self.version);
        let fork_tag = format!("gpui-v{}", self.version);
        let gpui_branch = format!("v{}.{}.x", self.version.major, self.version.minor);
        let fork_branch = format!("gpui-{gpui_branch}");
        let mut repositories = Vec::new();
        let mut crates = Vec::new();
        let mut new_crates = 0;
        let mut existing_crates = 0;
        for group in &self.repositories {
            let (_, repo) = group
                .repository
                .split_once('/')
                .context("missing repository owner")?;
            let (tag, branch) = if group.repository == super::GPUI_REPOSITORY {
                (&gpui_tag, &gpui_branch)
            } else {
                (&fork_tag, &fork_branch)
            };
            let repository = RepositoryMatrixEntry {
                repository: &group.repository,
                repo,
                revision: &group.revision,
                upstream: group.upstream.as_deref(),
                tag,
                branch,
            };
            repositories.push(repository);
            for (index, krate) in group.crates.iter().enumerate() {
                let publish_wait_seconds = if krate.first_publish {
                    new_crates += 1;
                    if new_crates > 5 { 600 } else { 0 }
                } else {
                    existing_crates += 1;
                    if existing_crates > 30 { 60 } else { 0 }
                };
                crates.push(CrateMatrixEntry {
                    repository,
                    name: &krate.name,
                    manifest: &krate.manifest,
                    first_publish: krate.first_publish,
                    prepare_ref: index == 0,
                    publish_wait_seconds,
                    runner: match krate.original_name.as_str() {
                        "windows-capture" | "gpui_renderer_d3d11" | "gpui_platform_windows" => {
                            "windows-2022"
                        }
                        "gpui_platform_apple" | "gpui_platform_macos" => {
                            "namespace-profile-mac-large-xcode26"
                        }
                        _ => "namespace-profile-16x32-ubuntu-2204",
                    },
                    // `cargo publish` verifies with default features. scap's default `wayland`
                    // feature needs system dbus and pipewire libraries, and GPUI only uses `x11`.
                    publish_args: match krate.original_name.as_str() {
                        "zed-scap" => "--no-default-features --features x11",
                        _ => "",
                    },
                });
            }
        }
        let mut output = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(output)?;
        writeln!(
            output,
            "repositories={}",
            serde_json::to_string(&repositories)?
        )?;
        writeln!(output, "crates={}", serde_json::to_string(&crates)?)?;
        writeln!(output, "release_plan={}", serde_json::to_string(self)?)?;
        Ok(())
    }
}

pub(super) fn build(
    graph: &PackageGraph,
    plan: &[PublishPlanEntry<'_>],
    checked: &[CheckedCrate],
    sha: &GitSha,
    version: semver::Version,
) -> Result<Release> {
    let mut repositories = indexmap::IndexMap::<String, RepositoryRelease>::new();
    let mut targets = BTreeMap::new();
    ensure!(plan.len() == checked.len(), "incomplete GPUI registry plan");
    for (entry, checked) in plan.iter().zip(checked) {
        let (name, first_publish) = match &checked.state {
            PublishState::NotPublished { target_crate_name } => (target_crate_name, true),
            PublishState::ReadyForUpdate
            | PublishState::RequiresCratesIoUpdates {
                missing_workflow: false,
                enable_trusted_only: false,
                ..
            } => (&checked.name, false),
            PublishState::RequiresCratesIoUpdates { .. } => anyhow::bail!(
                "{} is not ready for trusted publishing: {:?}. Run `gpui plan --update-registry` to configure it.",
                checked.name,
                checked.state
            ),
        };
        let repository = entry.repository.name();
        let revision = entry.repository.revision(sha).as_ref();
        let group = repositories
            .entry(repository.clone())
            .or_insert_with(|| RepositoryRelease {
                repository: repository.clone(),
                revision: revision.to_owned(),
                upstream: entry.repository.upstream().map(str::to_owned),
                crates: Vec::new(),
                dependencies: BTreeMap::new(),
                prerequisites: BTreeSet::new(),
            });
        ensure!(
            group.revision == revision && group.upstream.as_deref() == entry.repository.upstream(),
            "{repository} is required from multiple source checkouts; cannot create one GPUI tag"
        );
        group.crates.push(CrateRelease {
            original_name: entry.package.name().to_owned(),
            name: name.to_string(),
            manifest: relative_manifest(graph, entry.package)?,
            first_publish,
        });
        targets.insert(entry.package.id(), (repository, name));
    }

    // Cargo resolves all GPUI members, including private tools with path pins to
    // crates we rename or bump. Fork workspaces are pruned to the release set.
    let forks = plan
        .iter()
        .map(|entry| entry.package)
        .filter(|package| !package.in_workspace());
    for package in graph.workspace().iter().chain(forks) {
        let target = targets.get(package.id());
        let repository = target.map_or(super::GPUI_REPOSITORY, |(name, _)| name.as_str());
        let group = repositories
            .get_mut(repository)
            .context("missing release repository")?;
        for link in package.direct_links() {
            let dependency = link.to();
            let Some((target_repository, name)) = targets.get(dependency.id()) else {
                continue;
            };
            let same_repository = *target_repository == group.repository;
            if !same_repository {
                if link.dev_only() || target.is_none() {
                    continue;
                }
                group.prerequisites.insert(target_repository.clone());
            }
            let edits = group
                .dependencies
                .entry(relative_manifest(graph, package)?)
                .or_default();
            let edit = DependencyEdit {
                original_name: dependency.name().to_owned(),
                name: name.to_string(),
                same_repository,
            };
            if let Some(previous) = edits.insert(link.dep_name().to_owned(), edit) {
                ensure!(
                    edits.get(link.dep_name()) == Some(&previous),
                    "conflicting release targets for {} in {}",
                    link.dep_name(),
                    package.manifest_path()
                );
            }
        }
    }

    // Cargo resolves the entire workspace when publishing even a single package.
    let mut ordered = Vec::new();
    while !repositories.is_empty() {
        let ready = repositories
            .values()
            .find(|repository| {
                repository
                    .prerequisites
                    .iter()
                    .all(|name| !repositories.contains_key(name))
            })
            .map(|repository| repository.repository.clone())
            .context("GPUI release repositories have cyclic Cargo dependencies")?;
        ordered.push(
            repositories
                .shift_remove(&ready)
                .context("release repository disappeared")?,
        );
    }
    Ok(Release {
        version,
        repositories: ordered,
    })
}

fn relative_manifest(graph: &PackageGraph, package: PackageMetadata<'_>) -> Result<PathBuf> {
    let manifest = package.manifest_path().as_std_path();
    let root = if package.in_workspace() {
        graph.workspace().root().as_std_path()
    } else {
        manifest
            .ancestors()
            .find(|path| path.join(".git").exists())
            .with_context(|| format!("cannot find Git checkout for {}", manifest.display()))?
    };
    Ok(manifest.strip_prefix(root)?.to_owned())
}
