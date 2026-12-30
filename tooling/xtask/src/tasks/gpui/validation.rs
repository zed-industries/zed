//! Rules that the crates selected for a GPUI release have to satisfy.
//!
//! To add a rule, implement [`Rule`] in a submodule and list it in [`RULES`].

mod apache_licensed;
mod unique_publish_names;

use std::{collections::BTreeSet, fmt};

use guppy::graph::{DependencyDirection, ExternalSource, PackageMetadata, PackageSet};
use thiserror::Error;

use super::crate_graph::is_zed_fork;
use crate::tasks::gpui::publish_plan::PublishPlanEntry;

const RULES: &[&dyn Rule] = &[
    &apache_licensed::ApacheLicensed,
    &unique_publish_names::UniquePublishNames,
    &PackageDescriptions,
    &CratesIoPublishing,
    &ZedOwnedRepositories,
];

/// A check over the crates selected for a GPUI release.
pub(crate) trait Rule {
    /// What the rule guarantees, used to label the violations it reports.
    fn name(&self) -> &'static str;

    /// Returns one violation per crate that breaks the rule.
    fn check(
        &self,
        plan: &[PublishPlanEntry<'_>],
        dependencies: &[PackageMetadata<'_>],
    ) -> Vec<Violation>;
}

/// Why a crate does not satisfy a [`Rule`].
pub(crate) type Violation = Box<dyn std::error::Error + Send + Sync>;

/// Runs every rule and reports all violations at once, so that a single run
/// surfaces everything that needs fixing.
pub fn validate(
    plan: &[PublishPlanEntry<'_>],
    dependencies: &PackageSet<'_>,
) -> Result<(), ValidationError> {
    let dependencies: Vec<_> = dependencies
        .packages(DependencyDirection::Forward)
        .collect();
    validate_with(RULES, plan, &dependencies)
}

struct CratesIoPublishing;

impl Rule for CratesIoPublishing {
    fn name(&self) -> &'static str {
        "release crates can publish to crates.io"
    }

    fn check(&self, plan: &[PublishPlanEntry<'_>], _: &[PackageMetadata<'_>]) -> Vec<Violation> {
        let selected: BTreeSet<_> = plan.iter().map(|entry| entry.package.id()).collect();
        let mut violations = Vec::new();
        for entry in plan {
            let package = entry.package;
            let policy = package.publish();
            // Only members inheriting the release override can be selected with
            // `publish = false`. Forks and registry allowlists are never changed.
            if !(policy.can_publish_to_crates_io() || package.in_workspace() && policy.is_never()) {
                violations
                    .push(format!("{} disallows publishing to crates.io", package.name()).into());
            }
            for link in package.direct_links().filter(|link| !link.dev_only()) {
                let dependency = link.to();
                if dependency.source().is_local() && !selected.contains(dependency.id()) {
                    violations.push(
                        format!(
                            "{} requires {}, which is private or outside the GPUI workspace",
                            package.name(),
                            dependency.name()
                        )
                        .into(),
                    );
                }
            }
        }
        violations
    }
}

struct PackageDescriptions;

impl Rule for PackageDescriptions {
    fn name(&self) -> &'static str {
        "crate descriptions"
    }

    fn check(&self, plan: &[PublishPlanEntry<'_>], _: &[PackageMetadata<'_>]) -> Vec<Violation> {
        plan.iter()
            .filter(|entry| {
                entry
                    .package
                    .description()
                    .is_none_or(|description| description.trim().is_empty())
            })
            .map(|entry| {
                format!(
                    "{} requires a non-empty package description for crates.io",
                    entry.package.name()
                )
                .into()
            })
            .collect()
    }
}

struct ZedOwnedRepositories;

impl Rule for ZedOwnedRepositories {
    fn name(&self) -> &'static str {
        "Zed-owned repositories"
    }

    fn check(
        &self,
        plan: &[PublishPlanEntry<'_>],
        dependencies: &[PackageMetadata<'_>],
    ) -> Vec<Violation> {
        dependencies
            .iter()
            .filter_map(|package| {
                let source = package.source();
                if let Some(ExternalSource::Git { repository, .. }) = source.parse_external()
                    && !is_zed_fork(source)
                    && !plan.iter().any(|entry| entry.package.id() == package.id())
                {
                    return Some(
                        format!(
                            "{} requires a fork of {repository} accessible to Zed Zippy (set GH_TOKEN to a zed-industries installation token to discover existing forks)",
                            package.name()
                        ).into(),
                    );
                }
                None
            })
            .collect()
    }
}

fn validate_with(
    rules: &[&dyn Rule],
    plan: &[PublishPlanEntry<'_>],
    dependencies: &[PackageMetadata<'_>],
) -> Result<(), ValidationError> {
    let violations = rules
        .iter()
        .flat_map(|rule| {
            rule.check(plan, dependencies)
                .into_iter()
                .map(|violation| (rule.name(), violation))
        })
        .collect::<Vec<_>>();

    if violations.is_empty() {
        return Ok(());
    }
    Err(ValidationError { violations })
}

#[derive(Debug, Error)]
pub struct ValidationError {
    violations: Vec<(&'static str, Violation)>,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "found {count} violation(s) in the GPUI crate graph:",
            count = self.violations.len()
        )?;
        for (rule, violation) in &self.violations {
            write!(formatter, "\n  [{rule}] {violation}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use anyhow::Result;
    use indoc::{formatdoc, indoc};

    use super::*;
    use crate::tasks::gpui::{crate_graph, publish_plan};

    #[test]
    fn only_inherited_publish_defaults_are_overridden() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let manifest = root.join("Cargo.toml");
        let workspace = |publish: &str| {
            formatdoc! {r#"
                [workspace]
                members = ["gpui", "tools"]

                [workspace.package]
                publish = {publish}
            "#}
        };
        fs::write(&manifest, workspace("false"))?;
        for (name, policy) in [
            ("gpui", "publish.workspace = true"),
            ("tools", "publish = false"),
        ] {
            let member = root.join(name);
            fs::create_dir_all(member.join("src"))?;
            fs::write(member.join("src/lib.rs"), "")?;
            fs::write(
                member.join("Cargo.toml"),
                formatdoc! {r#"
                    [package]
                    name = "{name}"
                    version = "0.1.0"
                    {policy}
                "#},
            )?;
        }
        let graph = crate_graph::load_workspace_graph(&manifest)?;
        let plan = publish_plan::build_publish_plan(&graph)?;
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.first().map(|entry| entry.package.name()), Some("gpui"));
        assert!(CratesIoPublishing.check(&plan, &[]).is_empty());

        fs::write(&manifest, workspace(r#"["private"]"#))?;
        let graph = crate_graph::load_workspace_graph(&manifest)?;
        let plan = publish_plan::build_publish_plan(&graph)?;
        assert_eq!(CratesIoPublishing.check(&plan, &[]).len(), 1);
        Ok(())
    }

    #[derive(Debug, Error)]
    #[error("{0} is held together with tape")]
    struct Ramshackle(&'static str);

    struct Failing;

    impl Rule for Failing {
        fn name(&self) -> &'static str {
            "crates are structurally sound"
        }

        fn check(&self, _: &[PublishPlanEntry<'_>], _: &[PackageMetadata<'_>]) -> Vec<Violation> {
            vec![
                Violation::from(Ramshackle("util")),
                Violation::from(Ramshackle("gpui")),
            ]
        }
    }

    #[test]
    fn labels_each_violation_with_the_rule_that_found_it() {
        assert!(validate_with(&[], &[], &[]).is_ok());

        let error = validate_with(&[&Failing], &[], &[])
            .expect_err("expected the failing rule to be reported");
        assert_eq!(
            error.to_string(),
            indoc! {"
                found 2 violation(s) in the GPUI crate graph:
                  [crates are structurally sound] util is held together with tape
                  [crates are structurally sound] gpui is held together with tape"}
        );
    }
}
