use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, ensure};
use guppy::{PackageId, graph::PackageGraph};
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, value};

use super::release::{DependencyEdit, Release};

pub(super) fn release_members(graph: &PackageGraph) -> Result<Vec<&PackageId>> {
    let workspace = graph.workspace();
    // Cargo metadata can't distinguish an explicit opt-out from inheriting
    // the workspace's `publish = false`. Preparation only flips the latter.
    let root = workspace.root().join("Cargo.toml");
    let enable_inherited = workspace.iter().any(|package| package.publish().is_never())
        && workspace_publish(&fs::read_to_string(root)?.parse()?) == Some(false);
    let mut members = Vec::new();
    for package in workspace.iter() {
        if !package.publish().is_never() {
            members.push(package.id());
        } else if enable_inherited {
            let manifest = cargo_toml::Manifest::from_slice(&fs::read(package.manifest_path())?)?;
            if manifest
                .package
                .is_some_and(|package| !package.publish.is_set())
            {
                members.push(package.id());
            }
        }
    }
    Ok(members)
}

fn workspace_publish(root: &DocumentMut) -> Option<bool> {
    root.get("workspace")?
        .get("package")?
        .get("publish")?
        .as_bool()
}

pub(super) fn prepare(plan: &Path, repository: &str, checkout: &Path) -> Result<()> {
    let release: Release = serde_json::from_slice(&fs::read(plan)?)?;
    let group = release
        .repositories
        .iter()
        .find(|group| group.repository == repository)
        .with_context(|| format!("{repository} is not in the GPUI release plan"))?;
    let head = super::run_command(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(checkout)
            .stdout(std::process::Stdio::piped()),
    )?;
    ensure!(
        std::str::from_utf8(&head.stdout)?.trim() == group.revision,
        "{repository} checkout does not match planned revision {}",
        group.revision
    );

    let all_manifests: BTreeSet<PathBuf> = group
        .dependencies
        .keys()
        .chain(group.crates.iter().map(|krate| &krate.manifest))
        .cloned()
        .collect();
    let mut documents = BTreeMap::new();
    for manifest in all_manifests
        .iter()
        .map(PathBuf::as_path)
        .chain([Path::new("Cargo.toml")])
    {
        ensure!(
            manifest
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_))),
            "invalid repository-relative manifest path: {}",
            manifest.display()
        );
        let path = checkout.join(manifest);
        let contents = fs::read_to_string(&path)?;
        let document: DocumentMut = contents
            .parse()
            .with_context(|| format!("invalid manifest {}", path.display()))?;
        documents.insert(manifest.to_owned(), (contents, document));
    }

    let version = release.version.to_string();
    for krate in &group.crates {
        let (_, document) = documents
            .get_mut(&krate.manifest)
            .context("missing crate manifest")?;
        *document =
            super::update_crate_package_fields(&document.to_string(), &krate.name, &version)?
                .parse()?;
        if krate.original_name != krate.name {
            if document.get("lib").is_none()
                && checkout
                    .join(&krate.manifest)
                    .with_file_name("src")
                    .join("lib.rs")
                    .is_file()
            {
                document["lib"] = Item::Table(Table::new());
            }
            if let Some(library) = document.get_mut("lib").and_then(Item::as_table_like_mut)
                && !library.contains_key("name")
            {
                library.insert("name", value(krate.original_name.replace('-', "_")));
            }
        }
    }

    let same_repo_crates: BTreeMap<&str, &str> = group
        .crates
        .iter()
        .map(|krate| (krate.original_name.as_str(), krate.name.as_str()))
        .collect();
    let mut inherited = BTreeMap::new();
    for manifest in &all_manifests {
        let edits = group.dependencies.get(manifest);
        let (_, document) = documents
            .get_mut(manifest)
            .context("missing dependency manifest")?;
        visit_dependencies(document.as_table_mut(), |dependencies, development| {
            for (alias, specification) in dependencies.iter_mut() {
                let alias = alias.get();
                if let Some(edit) = edits.and_then(|edits| edits.get(alias)) {
                    if specification.get("workspace").and_then(Item::as_bool) == Some(true) {
                        if let Some(previous) = inherited.insert(alias.to_owned(), edit) {
                            ensure!(previous == edit, "conflicting inherited dependency {alias}");
                        }
                    } else if dependency_name(specification, alias) == edit.original_name {
                        rewrite_dependency(specification, edit, &version, development)?;
                    }
                } else if development && specification.get("path").is_some() {
                    // Private helpers and Git crates' dev dependencies aren't in the plan.
                    let name = same_repo_crates.get(dependency_name(specification, alias));
                    let table = specification
                        .as_table_like_mut()
                        .context("invalid dev-dependency")?;
                    table.remove("version");
                    if let Some(name) = name {
                        table.insert("package", value(*name));
                    }
                }
            }
            Ok(())
        })?;
    }
    let (_, root) = documents
        .get_mut(Path::new("Cargo.toml"))
        .context("missing root manifest")?;
    if group.repository == super::GPUI_REPOSITORY {
        if workspace_publish(root) == Some(false) {
            root["workspace"]["package"]["publish"] = value(true);
        }
    } else {
        prune_fork_workspace_members(root, &group.crates);
    }
    for (alias, edit) in inherited {
        let specification = root
            .get_mut("workspace")
            .and_then(|workspace| workspace.get_mut("dependencies"))
            .and_then(|dependencies| dependencies.get_mut(&alias))
            .with_context(|| format!("missing inherited dependency {alias}"))?;
        rewrite_dependency(specification, edit, &version, false)?;
    }
    for krate in &group.crates {
        if krate.original_name != krate.name {
            super::update_profile_override_in_doc(root, &krate.original_name, &krate.name)?;
        }
    }

    // Cargo strips versionless path dev-dependencies from the archive. Leaving a version
    // on a dev-only edge can require a crate that cannot be published until after this one.
    let shared = root
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .cloned();
    for manifest in &all_manifests {
        let (_, document) = documents
            .get_mut(manifest)
            .context("missing dependency manifest")?;
        visit_dependencies(document.as_table_mut(), |dependencies, development| {
            if development {
                for (alias, specification) in dependencies.iter_mut() {
                    if specification.get("workspace").and_then(Item::as_bool) == Some(true)
                        && let Some(path) = shared.as_ref().and_then(|deps| deps.get(alias.get()))
                        && path.get("path").is_some()
                    {
                        expand_development_path(manifest, specification, path)?;
                    }
                }
            }
            Ok(())
        })?;
    }

    for (manifest, (original, document)) in documents {
        let contents = document.to_string();
        if contents != original {
            fs::write(checkout.join(manifest), contents)?;
        }
    }
    Ok(())
}

fn expand_development_path(manifest: &Path, specification: &mut Item, shared: &Item) -> Result<()> {
    let mut expanded = shared.clone();
    let shared = expanded
        .as_table_like_mut()
        .context("invalid workspace path dependency")?;
    let path = shared
        .get("path")
        .and_then(Item::as_str)
        .context("missing workspace dependency path")?;
    let parents = manifest.parent().context("missing manifest directory")?;
    let path = format!("{}{path}", "../".repeat(parents.components().count()));
    shared.insert("path", value(path));
    shared.remove("version");
    let local = specification
        .as_table_like()
        .context("invalid inherited dev-dependency")?;
    for (key, item) in local.iter() {
        if key == "workspace" {
            continue;
        }
        if key == "features"
            && let Some(shared_features) = shared.get_mut("features").and_then(Item::as_array_mut)
            && let Some(local_features) = item.as_array()
        {
            shared_features.extend(local_features.iter().cloned());
        } else {
            shared.insert(key, item.clone());
        }
    }
    *specification = Item::Value(
        expanded
            .into_value()
            .map_err(|_| anyhow::anyhow!("invalid workspace path dependency"))?,
    );
    Ok(())
}

fn dependency_name<'a>(specification: &'a Item, alias: &'a str) -> &'a str {
    specification
        .get("package")
        .and_then(Item::as_str)
        .unwrap_or(alias)
}

fn visit_dependencies(
    manifest: &mut dyn TableLike,
    mut visit: impl FnMut(&mut dyn TableLike, bool) -> Result<()>,
) -> Result<()> {
    fn visit_tables(
        table: &mut dyn TableLike,
        visit: &mut impl FnMut(&mut dyn TableLike, bool) -> Result<()>,
    ) -> Result<()> {
        for (key, development) in [
            ("dependencies", false),
            ("build-dependencies", false),
            ("dev-dependencies", true),
        ] {
            if let Some(dependencies) = table.get_mut(key).and_then(Item::as_table_like_mut) {
                visit(dependencies, development)?;
            }
        }
        Ok(())
    }
    visit_tables(manifest, &mut visit)?;
    if let Some(targets) = manifest.get_mut("target").and_then(Item::as_table_like_mut) {
        for (_, target) in targets.iter_mut() {
            if let Some(target) = target.as_table_like_mut() {
                visit_tables(target, &mut visit)?;
            }
        }
    }
    Ok(())
}

fn prune_fork_workspace_members(root: &mut DocumentMut, crates: &[super::release::CrateRelease]) {
    let Some(workspace) = root.get_mut("workspace").and_then(Item::as_table_like_mut) else {
        return;
    };
    workspace.remove("default-members");
    if workspace.contains_key("members") {
        let members: Array = crates
            .iter()
            .filter_map(|krate| krate.manifest.parent()?.to_str())
            .filter(|parent| !parent.is_empty())
            .collect();
        workspace.insert("members", value(members));
    }
}

fn rewrite_dependency(
    specification: &mut Item,
    edit: &DependencyEdit,
    version: &str,
    development: bool,
) -> Result<()> {
    if specification.get("git").is_none() && specification.get("path").is_none() {
        return Ok(());
    }
    let table = specification
        .as_table_like_mut()
        .context("invalid dependency specification")?;
    for key in ["git", "rev", "branch", "tag", "registry"] {
        table.remove(key);
    }
    if !edit.same_repository {
        table.remove("path");
    }
    table.insert("package", value(&edit.name));
    if development && table.contains_key("path") {
        table.remove("version");
    } else {
        table.insert("version", value(format!("={version}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_registry_dependency_declarations_unchanged() -> Result<()> {
        let mut manifest: DocumentMut = indoc::indoc! {r#"
            [target.'cfg(target_os = "windows")'.dependencies]
            windows-capture = "1.3.6"
            calloop = "0.14.3"
        "#}
        .parse()?;
        visit_dependencies(manifest.as_table_mut(), |dependencies, development| {
            let specification = dependencies
                .get_mut("windows-capture")
                .context("missing windows-capture dependency")?;
            rewrite_dependency(
                specification,
                &DependencyEdit {
                    original_name: "windows-capture".into(),
                    name: "zed-windows-capture".into(),
                    same_repository: false,
                },
                "0.3.0",
                development,
            )
        })?;
        let dependencies = &manifest["target"]["cfg(target_os = \"windows\")"]["dependencies"];
        assert_eq!(dependencies["windows-capture"].as_str(), Some("1.3.6"));
        assert_eq!(dependencies["calloop"].as_str(), Some("0.14.3"));
        Ok(())
    }

    #[test]
    fn rewrites_dependencies_without_changing_their_aliases() -> Result<()> {
        let mut manifest: DocumentMut = indoc::indoc! {r#"
            [dependencies]
            local = { path = "crates/local", features = ["default-feature"] }
            fork = { git = "https://github.com/zed-industries/fork", rev = "abc", optional = true }

            [dev-dependencies]
            local = { workspace = true, features = ["test-support"] }
        "#}
        .parse()?;
        let local = DependencyEdit {
            original_name: "local".into(),
            name: "gpui_local".into(),
            same_repository: true,
        };
        let fork = DependencyEdit {
            original_name: "fork".into(),
            name: "zed-fork".into(),
            same_repository: false,
        };
        rewrite_dependency(
            &mut manifest["dependencies"]["local"],
            &local,
            "0.3.0",
            false,
        )?;
        rewrite_dependency(&mut manifest["dependencies"]["fork"], &fork, "0.3.0", false)?;
        let fork = &manifest["dependencies"]["fork"];
        assert!(fork.get("git").is_none() && fork.get("rev").is_none());
        assert_eq!(fork["package"].as_str(), Some("zed-fork"));
        assert_eq!(fork["version"].as_str(), Some("=0.3.0"));
        assert_eq!(fork["optional"].as_bool(), Some(true));

        let shared = manifest["dependencies"]["local"].clone();
        let development = &mut manifest["dev-dependencies"]["local"];
        expand_development_path(Path::new("crates/main/Cargo.toml"), development, &shared)?;
        assert_eq!(development["package"].as_str(), Some("gpui_local"));
        assert_eq!(development["path"].as_str(), Some("../../crates/local"));
        assert!(development.get("version").is_none());
        let features = development["features"]
            .as_array()
            .context("missing features")?;
        assert_eq!(
            features
                .iter()
                .filter_map(|feature| feature.as_str())
                .collect::<Vec<_>>(),
            ["default-feature", "test-support"]
        );
        Ok(())
    }

    #[test]
    fn prunes_unused_fork_workspace_members() -> Result<()> {
        let mut root: DocumentMut = indoc::indoc! {r#"
            [workspace]
            members = ["kept", "pruned"]
            default-members = ["pruned"]
        "#}
        .parse()?;
        let crates = [super::super::release::CrateRelease {
            original_name: "kept".into(),
            name: "zed-kept".into(),
            manifest: PathBuf::from("kept/Cargo.toml"),
            first_publish: true,
        }];
        prune_fork_workspace_members(&mut root, &crates);
        assert!(root["workspace"].get("default-members").is_none());
        assert_eq!(
            root["workspace"]["members"]
                .as_array()
                .context("missing members")?
                .iter()
                .filter_map(toml_edit::Value::as_str)
                .collect::<Vec<_>>(),
            ["kept"]
        );
        Ok(())
    }
}
