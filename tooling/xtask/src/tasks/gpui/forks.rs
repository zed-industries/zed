use std::{collections::BTreeMap, process::Command};

use anyhow::{Context as _, Result, ensure};
use guppy::graph::{DependencyDirection, ExternalSource, PackageSet};
use serde::Deserialize;

use super::{crate_graph::is_zed_fork, publish_plan::Repository};

pub(super) type Forks = BTreeMap<String, String>;

#[derive(Deserialize)]
struct RepositoryMetadata {
    full_name: String,
    source: Option<ForkSource>,
}

#[derive(Deserialize)]
struct ForkSource {
    full_name: String,
}

fn public_repository(name: &str) -> Result<RepositoryMetadata> {
    let output = Command::new("curl")
        .args(["--fail", "--silent", "--show-error", "--location"])
        .arg(format!("https://api.github.com/repos/{name}"))
        .output()
        .context("failed to query public upstream metadata")?;
    ensure!(
        output.status.success(),
        "public GitHub lookup for {name} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("invalid public GitHub response for {name}"))
}

fn api<T: serde::de::DeserializeOwned>(endpoint: &str, arguments: &[&str]) -> Result<T> {
    let output = Command::new("gh")
        .args(["api", "--hostname", "github.com", endpoint])
        .args(arguments)
        .output()
        .context("failed to run gh for GPUI fork discovery")?;
    ensure!(
        output.status.success(),
        "GitHub lookup {endpoint} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("invalid GitHub response for {endpoint}"))
}

pub(super) fn discover(dependencies: &PackageSet<'_>) -> Result<Forks> {
    let sources: BTreeMap<_, _> = dependencies
        .packages(DependencyDirection::Forward)
        .filter_map(|package| {
            let source = package.source();
            if is_zed_fork(source) {
                return None;
            }
            match source.parse_external()? {
                ExternalSource::Git {
                    repository,
                    resolved,
                    ..
                } => Repository::fork(repository, resolved)
                    .ok()
                    .map(|parsed| (repository, parsed.name())),
                _ => None,
            }
        })
        .collect();
    if sources.is_empty() || std::env::var_os("GH_TOKEN").is_none() {
        return Ok(Forks::new());
    }

    #[derive(Deserialize)]
    struct InstallationPage {
        repositories: Vec<InstalledRepository>,
    }

    #[derive(Deserialize)]
    struct InstalledRepository {
        full_name: String,
        fork: bool,
    }
    let pages: Vec<InstallationPage> = api(
        "installation/repositories?per_page=100",
        &["--paginate", "--slurp"],
    )?;
    let mut by_root = BTreeMap::<String, Vec<String>>::new();
    for repo in pages.into_iter().flat_map(|page| page.repositories) {
        let name = repo.full_name.to_ascii_lowercase();
        if repo.fork && name.starts_with("zed-industries/") {
            let metadata: RepositoryMetadata = api(&format!("repos/{name}"), &[])?;
            if let Some(root) = metadata.source {
                by_root
                    .entry(root.full_name.to_ascii_lowercase())
                    .or_default()
                    .push(name);
            }
        }
    }
    let mut upstream_roots = BTreeMap::new();
    let mut resolved = Forks::new();
    for (url, source) in sources {
        if !upstream_roots.contains_key(&source) {
            let metadata = public_repository(&source)?;
            let root = metadata
                .source
                .map_or(metadata.full_name, |root| root.full_name);
            upstream_roots.insert(source.clone(), root.to_ascii_lowercase());
        }
        let candidates = by_root
            .get(&upstream_roots[&source])
            .map_or(&[][..], Vec::as_slice);
        match candidates {
            [fork] => {
                resolved.insert(url.to_owned(), fork.clone());
            }
            [] => {}
            _ => anyhow::bail!(
                "multiple Zed Zippy-accessible forks match {source}: {}",
                candidates.join(", ")
            ),
        }
    }
    Ok(resolved)
}
