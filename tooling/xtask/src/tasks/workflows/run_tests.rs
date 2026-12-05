use gh_workflow::{
    Container, Event, Expression, Input, Job, Level, MergeGroup, Permissions, Port, PullRequest,
    Push, Run, Step, Strategy, Use, UsesJob, Workflow,
};
use indexmap::IndexMap;
use indoc::formatdoc;
use serde_json::json;

use crate::tasks::workflows::{
    steps::{
        CommonJobConditions, CommonPermissionSets, cache_rust_dependencies_namespace,
        repository_owner_guard_expression, use_clang,
    },
    vars::{self, PathCondition},
};

use super::{
    deploy_docs,
    runners::{self, Arch, Platform},
    steps::{self, FluentBuilder, NamedJob, named, release_job},
};

pub(crate) fn run_tests() -> Workflow {
    // Specify anything which should potentially skip full test suite in this regex:
    // - docs/
    // - script/update_top_ranking_issues/
    // - .github/ISSUE_TEMPLATE/
    // - .github/workflows/  (except .github/workflows/ci.yml)
    // - .wezel/
    // - extensions/  (these have their own test workflow)
    let should_run_tests = PathCondition::inverted(
        "run_tests",
        r"^(docs/|script/update_top_ranking_issues/|\.github/(ISSUE_TEMPLATE|workflows/(?!run_tests))|[.]wezel/|extensions/)",
    );
    let should_check_docs = PathCondition::new("run_docs", r"^(docs/|crates/.*\.rs)");
    let should_check_scripts = PathCondition::new(
        "run_action_checks",
        r"^\.github/(workflows/|actions/|actionlint.yml)|tooling/xtask|script/",
    );
    let should_check_licences = PathCondition::new(
        "run_licenses",
        r"^(Cargo\.lock$|script/.*licenses|(?:.*/)?LICENSE[^/]*$)",
    );

    let orchestrate = orchestrate(&[
        &should_check_scripts,
        &should_check_docs,
        &should_check_licences,
        &should_run_tests,
    ]);

    let freebsd_build = should_run_tests
        .and_not_in_merge_queue()
        .then(build_freebsd_remote_server());

    let mut jobs = vec![
        orchestrate,
        check_style(),
        should_run_tests
            .and_not_in_merge_queue()
            .then(clippy(Platform::Windows, None, true)),
        should_run_tests
            .and_always()
            .then(clippy(Platform::Linux, None, true)),
        should_run_tests
            .and_not_in_merge_queue()
            .then(clippy(Platform::Mac, None, true)),
        should_run_tests.and_not_in_merge_queue().then(clippy(
            Platform::Mac,
            Some(Arch::X86_64),
            true,
        )),
        should_run_tests
            .and_not_in_merge_queue()
            .then(run_platform_tests(Platform::Windows)),
        should_run_tests
            .and_not_in_merge_queue()
            .then(run_platform_tests(Platform::Linux)),
        should_run_tests
            .and_not_in_merge_queue()
            .then(run_platform_tests(Platform::Mac)),
        should_run_tests
            .and_not_in_merge_queue()
            .then(run_sandbox_tests_windows_arm()),
        should_run_tests
            .and_not_in_merge_queue()
            .then(miri_scheduler()),
        should_run_tests.and_not_in_merge_queue().then(doctests()),
        should_run_tests
            .and_not_in_merge_queue()
            .then(check_workspace_binaries()),
        should_run_tests.and_not_in_merge_queue().then(check_wasm()),
        freebsd_build,
        should_run_tests.and_always().then(check_dependencies()), // could be more specific here?
        should_check_docs
            .and_not_in_merge_queue()
            .then(deploy_docs::check_docs()),
        should_check_licences
            .and_not_in_merge_queue()
            .then(check_licenses()),
        should_check_scripts.and_always().then(check_scripts(true)),
    ];
    for (platform, arch) in [
        (Platform::Linux, Arch::X86_64),
        (Platform::Mac, Arch::AARCH64),
        (Platform::Windows, Arch::X86_64),
    ] {
        let condition = if platform == Platform::Linux {
            should_run_tests.and_always()
        } else {
            should_run_tests.and_not_in_merge_queue()
        };
        jobs.push(condition.then(check_remote_server(platform, arch)));
    }
    let ext_tests = extension_tests();
    let tests_pass = tests_pass(&jobs, &[&ext_tests.name]);

    // TODO: For merge queues, this should fail in the merge queue context
    jobs.push(
        should_run_tests
            .and_always()
            .then(check_postgres_and_protobuf_migrations()),
    ); // could be more specific here?

    named::workflow()
        .with_minimal_permissions()
        .add_event(
            Event::default()
                .push(
                    Push::default()
                        .add_branch("main")
                        .add_branch("v[0-9]+.[0-9]+.x"),
                )
                .pull_request(PullRequest::default().add_branch("**"))
                .merge_group(MergeGroup::default()),
        )
        .concurrency(vars::one_workflow_per_non_main_branch())
        .add_env(("CARGO_TERM_COLOR", "always"))
        .add_env(("RUST_BACKTRACE", 1))
        .add_env(("CARGO_INCREMENTAL", 0))
        .map(|mut workflow| {
            for mut job in jobs {
                if !matches!(job.name.as_str(), "orchestrate" | "check_style") {
                    job.job = job.job.add_need("check_style");
                }
                workflow = workflow.add_job(job.name, job.job)
            }
            workflow
        })
        .add_job(ext_tests.name, ext_tests.job.add_need("check_style"))
        .add_job(tests_pass.name, tests_pass.job)
}

/// Controls which features `orchestrate_impl` includes in the generated script.
#[derive(PartialEq, Eq)]
enum OrchestrateTarget {
    /// For the main Zed repo: includes the cargo package filter and extension
    /// change detection, but no working-directory scoping.
    ZedRepo,
    /// For individual extension repos: scopes changed-file detection to the
    /// working directory, with no package filter or extension detection.
    Extension,
}

// Generates a bash script that checks changed files against regex patterns
// and sets GitHub output variables accordingly
pub fn orchestrate(rules: &[&PathCondition]) -> NamedJob {
    orchestrate_impl(rules, OrchestrateTarget::ZedRepo)
}

pub fn orchestrate_for_extension(rules: &[&PathCondition]) -> NamedJob {
    orchestrate_impl(rules, OrchestrateTarget::Extension)
}

fn orchestrate_impl(rules: &[&PathCondition], target: OrchestrateTarget) -> NamedJob {
    let name = "orchestrate".to_owned();
    let step_name = "filter".to_owned();
    let mut script = String::new();

    script.push_str(indoc::indoc! {r#"
        set -euo pipefail
        if [ -z "$GITHUB_BASE_REF" ]; then
          echo "Not in a PR context (i.e., push to main/stable/preview)"
          COMPARE_REV="$(git rev-parse HEAD~1)"
        else
          echo "In a PR context comparing to pull_request.base.ref"
          git fetch origin "$GITHUB_BASE_REF" --depth=350
          COMPARE_REV="$(git merge-base "origin/${GITHUB_BASE_REF}" HEAD)"
        fi
        CHANGED_FILES="$(git diff --name-only "$COMPARE_REV" "$GITHUB_SHA")"

    "#});

    if target == OrchestrateTarget::Extension {
        script.push_str(indoc::indoc! {r#"
        # When running from a subdirectory, git diff returns repo-root-relative paths.
        # Filter to only files within the current working directory and strip the prefix.
        REPO_SUBDIR="$(git rev-parse --show-prefix)"
        REPO_SUBDIR="${REPO_SUBDIR%/}"
        if [ -n "$REPO_SUBDIR" ]; then
            CHANGED_FILES="$(echo "$CHANGED_FILES" | grep "^${REPO_SUBDIR}/" | sed "s|^${REPO_SUBDIR}/||" || true)"
        fi

    "#});
    }

    script.push_str(indoc::indoc! {r#"
        check_pattern() {
          local output_name="$1"
          local pattern="$2"
          local grep_arg="$3"

          echo "$CHANGED_FILES" | grep "$grep_arg" "$pattern" && \
            echo "${output_name}=true" >> "$GITHUB_OUTPUT" || \
            echo "${output_name}=false" >> "$GITHUB_OUTPUT"
        }

    "#});

    let mut outputs = IndexMap::new();

    if target == OrchestrateTarget::ZedRepo {
        script.push_str(indoc::indoc! {r#"
        # Check for changes that require full rebuild (no filter)
        # Direct pushes to main/stable/preview always run full suite
        if [ -z "$GITHUB_BASE_REF" ]; then
          echo "Not a PR, running full test suite"
          echo "changed_packages=" >> "$GITHUB_OUTPUT"
        elif echo "$CHANGED_FILES" | grep -qP '^(rust-toolchain\.toml|\.cargo/|\.github/|Cargo\.(toml|lock)$)'; then
          echo "Toolchain, cargo config, or root Cargo files changed, will run all tests"
          echo "changed_packages=" >> "$GITHUB_OUTPUT"
        else
          # Extract changed directories from file paths
          CHANGED_DIRS=$(echo "$CHANGED_FILES" | \
            grep -oP '^(crates|tooling)/\K[^/]+' | \
            sort -u || true)

          # Build directory-to-package mapping using cargo metadata
          DIR_TO_PKG=$(cargo metadata --format-version=1 --no-deps 2>/dev/null | \
            jq -r '.packages[] | select(.manifest_path | test("crates/|tooling/")) | "\(.manifest_path | capture("(crates|tooling)/(?<dir>[^/]+)") | .dir)=\(.name)"')

          # Map directory names to package names
          FILE_CHANGED_PKGS=""
          for dir in $CHANGED_DIRS; do
            pkg=$(echo "$DIR_TO_PKG" | grep "^${dir}=" | cut -d= -f2 | head -1 || true)
            # Only add directories that map to a real root-workspace package.
            # Some directories (e.g. tooling/lints) belong to a separate workspace
            # and are not root members, so they have no mapping here. Previously we
            # fell back to the raw directory name, which fabricated a bogus package
            # (e.g. "lints") and produced a nextest filter like rdeps(lints) that
            # hard-errors ("operator didn't match any packages"). Skipping such
            # directories leaves the package set empty, which falls through to the
            # "run all tests" path below.
            if [ -n "$pkg" ]; then
              FILE_CHANGED_PKGS=$(printf '%s\n%s' "$FILE_CHANGED_PKGS" "$pkg")
            fi
          done
          FILE_CHANGED_PKGS=$(echo "$FILE_CHANGED_PKGS" | grep -v '^$' | sort -u || true)

          # If assets/ changed, add crates that depend on those assets
          if echo "$CHANGED_FILES" | grep -qP '^assets/'; then
            FILE_CHANGED_PKGS=$(printf '%s\n%s\n%s' "$FILE_CHANGED_PKGS" "settings" "assets" | sort -u)
          fi

          # Combine all changed packages
          ALL_CHANGED_PKGS=$(echo "$FILE_CHANGED_PKGS" | grep -v '^$' || true)

          if [ -z "$ALL_CHANGED_PKGS" ]; then
            echo "No package changes detected, will run all tests"
            echo "changed_packages=" >> "$GITHUB_OUTPUT"
          else
            # Build nextest filterset with rdeps for each package
            FILTERSET=$(echo "$ALL_CHANGED_PKGS" | \
              sed 's/.*/rdeps(&)/' | \
              tr '\n' '|' | \
              sed 's/|$//')
            echo "Changed packages filterset: $FILTERSET"
            echo "changed_packages=$FILTERSET" >> "$GITHUB_OUTPUT"
          fi
        fi

    "#});

        outputs.insert(
            "changed_packages".to_owned(),
            format!("${{{{ steps.{}.outputs.changed_packages }}}}", step_name),
        );
    }

    for rule in rules {
        assert!(
            rule.set_by_step
                .borrow_mut()
                .replace(name.clone())
                .is_none()
        );
        assert!(
            outputs
                .insert(
                    rule.name.to_owned(),
                    format!("${{{{ steps.{}.outputs.{} }}}}", step_name, rule.name)
                )
                .is_none()
        );

        let grep_arg = if rule.invert { "-qvP" } else { "-qP" };
        script.push_str(&format!(
            "check_pattern \"{}\" '{}' {}\n",
            rule.name, rule.pattern, grep_arg
        ));
    }

    if target == OrchestrateTarget::ZedRepo {
        script.push_str(DETECT_CHANGED_EXTENSIONS_SCRIPT);
        script.push_str("echo \"changed_extensions=$EXTENSIONS_JSON\" >> \"$GITHUB_OUTPUT\"\n");

        outputs.insert(
            "changed_extensions".to_owned(),
            format!("${{{{ steps.{}.outputs.changed_extensions }}}}", step_name),
        );
    }

    let job = Job::default()
        .runs_on(runners::LINUX_SMALL)
        .with_repository_owner_guard()
        .outputs(outputs)
        .when(target == OrchestrateTarget::ZedRepo, |this| {
            this.add_step(steps::harden_runner())
        })
        .add_step(steps::checkout_repo().with_deep_history_on_non_main())
        .add_step(Step::new(step_name.clone()).run(script).id(step_name));

    NamedJob { name, job }
}

pub fn tests_pass(jobs: &[NamedJob], extra_job_names: &[&str]) -> NamedJob {
    let mut script = String::from(indoc::indoc! {r#"
        set +x
        EXIT_CODE=0

        check_result() {
          echo "* $1: $2"
          if [[ "$2" != "skipped" && "$2" != "success" ]]; then EXIT_CODE=1; fi
        }

    "#});

    let all_names: Vec<&str> = jobs
        .iter()
        .map(|job| job.name.as_str())
        .chain(extra_job_names.iter().copied())
        .collect();

    let env_entries: Vec<_> = all_names
        .iter()
        .map(|name| {
            let env_name = format!("RESULT_{}", name.to_uppercase());
            let env_value = format!("${{{{ needs.{}.result }}}}", name);
            (env_name, env_value)
        })
        .collect();

    script.push_str(
        &all_names
            .iter()
            .zip(env_entries.iter())
            .map(|(name, (env_name, _))| format!("check_result \"{}\" \"${}\"", name, env_name))
            .collect::<Vec<_>>()
            .join("\n"),
    );

    script.push_str("\n\nexit $EXIT_CODE\n");

    let job = Job::default()
        .runs_on(runners::LINUX_SMALL)
        .needs(
            all_names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<String>>(),
        )
        .cond(repository_owner_guard_expression(true))
        .add_step(
            env_entries
                .into_iter()
                .fold(named::bash(&script), |step, env_item| {
                    step.add_env(env_item)
                }),
        );

    named::job(job)
}

/// Bash script snippet that detects changed extension directories from `$CHANGED_FILES`.
/// Assumes `$CHANGED_FILES` is already set. Sets `$EXTENSIONS_JSON` to a JSON array of
/// changed extension paths. Callers are responsible for writing the result to `$GITHUB_OUTPUT`.
pub(crate) const DETECT_CHANGED_EXTENSIONS_SCRIPT: &str = indoc::indoc! {r#"
    # Detect changed extension directories (excluding extensions/workflows)
    CHANGED_EXTENSIONS=$(echo "$CHANGED_FILES" | grep -oP '^extensions/[^/]+(?=/)' | sort -u | grep -v '^extensions/workflows$' || true)
    # Filter out deleted extensions
    EXISTING_EXTENSIONS=""
    for ext in $CHANGED_EXTENSIONS; do
        if [ -f "$ext/extension.toml" ]; then
            EXISTING_EXTENSIONS=$(printf '%s\n%s' "$EXISTING_EXTENSIONS" "$ext")
        fi
    done
    CHANGED_EXTENSIONS=$(echo "$EXISTING_EXTENSIONS" | sed '/^$/d')
    if [ -n "$CHANGED_EXTENSIONS" ]; then
        EXTENSIONS_JSON=$(echo "$CHANGED_EXTENSIONS" | jq -R -s -c 'split("\n") | map(select(length > 0))')
    else
        EXTENSIONS_JSON="[]"
    fi
"#};

const TS_QUERY_LS_FILE: &str = "ts_query_ls-x86_64-unknown-linux-gnu.tar.gz";
const CI_TS_QUERY_RELEASE: &str = "v3.15.1";

pub(crate) fn fetch_ts_query_ls() -> Step<Run> {
    named::bash(formatdoc!(
        r#"gh release download {CI_TS_QUERY_RELEASE} --repo ribru17/ts_query_ls --pattern {TS_QUERY_LS_FILE} --dir "$GITHUB_WORKSPACE""#
    ))
    .add_env(("GH_TOKEN", vars::GITHUB_TOKEN))
}

pub(crate) enum RunContext {
    ZedRepository,
    Extension,
}

pub(crate) fn run_ts_query_ls(context: RunContext) -> Step<Run> {
    named::bash(formatdoc!(
        r#"tar -xf "$GITHUB_WORKSPACE/{TS_QUERY_LS_FILE}" -C "$GITHUB_WORKSPACE"
        "$GITHUB_WORKSPACE/ts_query_ls" format --check {directory} || {{
            echo "Found unformatted queries, please format them with ts_query_ls."
            echo "For easy use, install the Tree-sitter query extension:"
            echo "zed://extension/tree-sitter-query"
            false
        }}"#,
        directory = match context {
            RunContext::Extension => "languages",
            RunContext::ZedRepository => ".",
        }
    ))
}

fn check_style() -> NamedJob {
    fn check_for_typos() -> Step<Use> {
        named::uses(
            "crate-ci",
            "typos",
            "2d0ce569feab1f8752f1dde43cc2f2aa53236e06",
        ) // v1.40.0
        .with(("config", "./.config/typos.toml"))
    }

    named::job(
        release_job(&[])
            .runs_on(runners::LINUX_MEDIUM)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(steps::setup_pnpm())
            .add_step(steps::prettier())
            .add_step(steps::cargo_fmt())
            .add_step(steps::script("./script/check-todos"))
            .add_step(steps::script("./script/check-keymaps"))
            .add_step(check_for_typos())
            .add_step(fetch_ts_query_ls())
            .add_step(run_ts_query_ls(RunContext::ZedRepository)),
    )
}

fn check_dependencies() -> NamedJob {
    fn install_cargo_shear() -> Step<Use> {
        steps::taiki_install_action("cargo-shear@1.14.1")
    }

    fn run_cargo_shear() -> Step<Run> {
        named::bash("cargo shear --locked --deny-warnings --check-test-targets")
    }

    fn check_cargo_lock() -> Step<Run> {
        named::bash("cargo update --locked --workspace")
    }

    fn check_crate_graph() -> Step<Run> {
        named::bash("cargo test --package xtask -- workspace::")
    }

    fn check_vulnerable_dependencies() -> Step<Use> {
        named::uses(
            "actions",
            "dependency-review-action",
            "67d4f4bd7a9b17a0db54d2a7519187c65e339de8", // v4
        )
        .if_condition(Expression::new("github.event_name == 'pull_request'"))
        .with(("license-check", false))
    }

    named::job(use_clang(
        release_job(&[])
            .runs_on(runners::LINUX_SMALL)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(install_cargo_shear())
            .add_step(run_cargo_shear())
            .add_step(check_cargo_lock())
            .add_step(check_crate_graph())
            .add_step(check_vulnerable_dependencies()),
    ))
}

fn check_wasm() -> NamedJob {
    fn install_nightly_wasm_toolchain() -> Step<Run> {
        named::bash(
            "rustup toolchain install nightly --component rust-src --target wasm32-unknown-unknown",
        )
    }

    fn cargo_check_wasm() -> Step<Run> {
        named::bash(concat!(
            "cargo -Zbuild-std=std,panic_abort ",
            "check --target wasm32-unknown-unknown -p gpui_platform -p cloud_api_client",
        ))
        .add_env((
            "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS",
            "-C target-feature=+atomics,+bulk-memory,+mutable-globals",
        ))
        .add_env(("RUSTC_BOOTSTRAP", "1"))
    }

    named::job(
        release_job(&[])
            .runs_on(runners::LINUX_LARGE)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::setup_cargo_config(Platform::Linux))
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(install_nightly_wasm_toolchain())
            .add_step(steps::setup_sccache(Platform::Linux))
            .add_step(cargo_check_wasm())
            .add_step(steps::show_sccache_stats(Platform::Linux))
            .add_step(steps::cleanup_cargo_config(Platform::Linux)),
    )
}

fn check_remote_server(platform: Platform, arch: Arch) -> NamedJob {
    let target = platform.target_triple(arch);
    let runner = match (platform, arch) {
        (Platform::Linux, Arch::X86_64) => runners::LINUX_LARGE,
        (Platform::Linux, Arch::AARCH64) => runners::LINUX_ARM_BUNDLER,
        (Platform::Mac, _) => runners::MAC_SMALL,
        (Platform::Windows, _) => runners::WINDOWS_DEFAULT,
    };
    let command = format!(
        "cargo --config .cargo/ci-config.toml check --locked --release --package remote_server --target {target}"
    );
    let check = match platform {
        Platform::Windows => {
            let architecture = match arch {
                Arch::X86_64 => "amd64",
                Arch::AARCH64 => "arm64",
            };
            named::pwsh(&formatdoc! {r#"
                $hostArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {{
                    "X64" {{ "amd64" }}
                    "Arm64" {{ "arm64" }}
                    default {{ throw "Unsupported architecture" }}
                }}
                Push-Location
                & "C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\Tools\Launch-VsDevShell.ps1" -Arch {architecture} -HostArch $hostArchitecture
                Pop-Location
                {command}
            "#})
        }
        Platform::Linux | Platform::Mac => named::bash(command),
    };
    NamedJob {
        name: format!("check_remote_server_{platform}_{arch}"),
        job: release_job(&[])
            .runs_on(runner)
            .when(platform == Platform::Linux, |job| {
                use_clang(job)
                    .add_env((format!("CC_{}", target.replace('-', "_")), "musl-gcc"))
                    .add_env((
                        format!(
                            "CARGO_TARGET_{}_RUSTFLAGS",
                            target.replace('-', "_").to_uppercase(),
                        ),
                        "-C target-feature=+crt-static",
                    ))
                    .add_step(steps::harden_runner())
            })
            .add_step(steps::checkout_repo())
            .when(platform != Platform::Windows, |job| {
                job.add_step(steps::cache_rust_dependencies_namespace())
            })
            .when(platform == Platform::Linux, |job| {
                job.add_step(steps::setup_linux())
            })
            .add_step(named::run(platform, &format!("rustup target add {target}")))
            .add_step(steps::setup_sccache(platform))
            .add_step(check)
            .add_step(steps::show_sccache_stats(platform)),
    }
}

fn check_workspace_binaries() -> NamedJob {
    named::job(use_clang(
        release_job(&[])
            .runs_on(runners::LINUX_LARGE)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::setup_cargo_config(Platform::Linux))
            .add_step(steps::cache_rust_dependencies_namespace())
            .map(steps::install_linux_dependencies)
            .add_step(steps::setup_sccache(Platform::Linux))
            .add_step(steps::script("cargo build -p collab"))
            .add_step(steps::script(
                "cargo build --workspace --bins --examples --features project_benchmarks/test-support",
            ))
            // Workspace builds enable gpui's `test-support`, which hides missing `cfg` gates.
            .add_step(steps::script("cargo test -p gpui --lib --no-run"))
            .add_step(steps::show_sccache_stats(Platform::Linux))
            .add_step(steps::cleanup_cargo_config(Platform::Linux)),
    ))
}

pub(crate) fn clippy(platform: Platform, arch: Option<Arch>, harden: bool) -> NamedJob {
    let target = arch.map(|arch| match platform {
        Platform::Mac => platform.target_triple(arch),
        _ => unimplemented!("cross-arch clippy not supported for {platform}/{arch}"),
    });
    let runner = match platform {
        Platform::Windows => runners::WINDOWS_DEFAULT,
        Platform::Linux => runners::LINUX_DEFAULT,
        Platform::Mac => runners::MAC_SMALL,
    };
    let mut job = release_job(&[])
        .runs_on(runner)
        .when(harden && platform == Platform::Linux, |this| {
            this.add_step(steps::harden_runner())
        })
        .add_step(steps::checkout_repo())
        .add_step(steps::setup_cargo_config(platform))
        .when(
            platform == Platform::Linux || platform == Platform::Mac,
            |this| this.add_step(steps::cache_rust_dependencies_namespace()),
        )
        .when(
            platform == Platform::Linux,
            steps::install_linux_dependencies,
        )
        .when_some(target, |this, target| {
            this.add_step(steps::install_rustup_target(target))
        })
        .add_step(steps::setup_sccache(platform))
        .add_step(steps::clippy(platform, target))
        .add_step(steps::show_sccache_stats(platform));
    if platform == Platform::Linux {
        job = use_clang(job);
    }
    let name = match arch {
        Some(arch) => format!("clippy_{platform}_{arch}"),
        None => format!("clippy_{platform}"),
    };
    NamedJob { name, job }
}

pub(crate) fn run_platform_tests(platform: Platform) -> NamedJob {
    run_platform_tests_impl(platform, true, true)
}

pub(crate) fn run_platform_tests_no_filter(platform: Platform) -> NamedJob {
    run_platform_tests_impl(platform, false, false)
}

fn run_platform_tests_impl(platform: Platform, filter_packages: bool, harden: bool) -> NamedJob {
    let runner = match platform {
        Platform::Windows => runners::WINDOWS_DEFAULT,
        Platform::Linux => runners::LINUX_DEFAULT,
        Platform::Mac => runners::MAC_DEFAULT,
    };
    NamedJob {
        name: format!("run_tests_{platform}"),
        job: release_job(&[])
            .runs_on(runner)
            .when(platform == Platform::Mac, |job| {
                job.add_env(("RUST_LIB_BACKTRACE", 0))
            })
            .when(platform == Platform::Linux, |job| {
                job.add_service(
                    "postgres",
                    Container::new("postgres:15@sha256:1b92e7a80c021647bf70f5d3eb66066a998e4f5cf43c07bb9dc9f729782cf88e")
                        .add_env(("POSTGRES_HOST_AUTH_METHOD", "trust"))
                        .ports(vec![Port::Name("5432:5432".into())])
                        .options(
                            "--health-cmd pg_isready \
                             --health-interval 500ms \
                             --health-timeout 5s \
                             --health-retries 10",
                        ),
                )
            })
            .when(harden && platform == Platform::Linux, |this| {
                this.add_step(steps::harden_runner())
            })
            .add_step(steps::checkout_repo())
            .add_step(steps::setup_cargo_config(platform))
            .when(platform == Platform::Mac, |this| {
                this.add_step(steps::cache_rust_dependencies_namespace())
            })
            .when(platform == Platform::Linux, |this| {
                use_clang(this.add_step(steps::cache_rust_dependencies_namespace()))
            })
            .when(platform == Platform::Linux, |job| {
                job.add_step(steps::setup_linux())
            })
            .add_step(steps::setup_node())
            .when(
                platform == Platform::Linux || platform == Platform::Mac,
                |job| job.add_step(steps::cargo_install_nextest()),
            )
            .add_step(steps::clear_target_dir_if_large(platform))
            .when(
                platform == Platform::Linux || platform == Platform::Mac,
                |job| job.add_step(steps::download_wasi_sdk()),
            )
            .add_step(steps::setup_sccache(platform))
            .when(filter_packages, |job| {
                job.add_step(
                    steps::cargo_nextest(platform).with_changed_packages_filter("orchestrate"),
                )
            })
            .when(!filter_packages, |job| {
                job.add_step(steps::cargo_nextest(platform))
            })
            .add_step(steps::show_sccache_stats(platform))
            .add_step(steps::cleanup_cargo_config(platform)),
    }
}

/// Runs the `sandbox` crate's tests on Windows 11, which the main Windows
/// runner (Windows Server 2022) can't stand in for: the Process Security
/// Environment API doesn't exist there, so tests that need it skip themselves.
fn run_sandbox_tests_windows_arm() -> NamedJob {
    // Fails the job if the runner image ever loses the API, rather than letting
    // the tests go back to skipping themselves and reporting a pass.
    fn require_process_security_environment() -> Step<Run> {
        named::pwsh(indoc::indoc! {r#"
            Add-Type -Namespace Zed -Name Kernel32 -MemberDefinition @'
            [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
            public static extern IntPtr LoadLibraryExW(string name, IntPtr file, uint flags);
            [DllImport("kernel32.dll", CharSet = CharSet.Ansi, SetLastError = true)]
            public static extern IntPtr GetProcAddress(IntPtr module, string name);
            '@
            $loadLibrarySearchSystem32 = 0x800
            $module = [Zed.Kernel32]::LoadLibraryExW("processmodel.dll", [IntPtr]::Zero, $loadLibrarySearchSystem32)
            if ($module -eq [IntPtr]::Zero) {
                throw "processmodel.dll could not be loaded on Windows build $([System.Environment]::OSVersion.Version)"
            }
            if ([Zed.Kernel32]::GetProcAddress($module, "CreateProcessSecurityEnvironment") -eq [IntPtr]::Zero) {
                throw "Windows build $([System.Environment]::OSVersion.Version) does not export CreateProcessSecurityEnvironment"
            }
        "#})
    }

    fn run_sandbox_tests() -> Step<Run> {
        named::pwsh("cargo test --locked --package sandbox")
    }

    named::job(
        release_job(&[])
            .runs_on(runners::WINDOWS_11_ARM)
            .add_step(steps::checkout_repo())
            .add_step(require_process_security_environment())
            .add_step(steps::setup_cargo_config(Platform::Windows))
            .add_step(run_sandbox_tests())
            .add_step(steps::cleanup_cargo_config(Platform::Windows)),
    )
}

pub(crate) fn check_postgres_and_protobuf_migrations() -> NamedJob {
    fn ensure_fresh_merge() -> Step<Run> {
        named::bash(indoc::indoc! {r#"
            if [ -z "$GITHUB_BASE_REF" ];
            then
              echo "BUF_BASE_BRANCH=$(git merge-base origin/main HEAD)" >> "$GITHUB_ENV"
            else
              git checkout -B temp
              git merge -q "origin/$GITHUB_BASE_REF" -m "merge main into temp"
              echo "BUF_BASE_BRANCH=$GITHUB_BASE_REF" >> "$GITHUB_ENV"
            fi
        "#})
    }

    fn bufbuild_setup_action() -> Step<Use> {
        named::uses(
            "bufbuild",
            "buf-setup-action",
            "a47c93e0b1648d5651a065437926377d060baa99", // v1.50.0
        )
        .add_with(("version", "v1.29.0"))
        .add_with(("github_token", vars::GITHUB_TOKEN))
    }

    fn bufbuild_breaking_action() -> Step<Use> {
        named::uses(
            "bufbuild",
            "buf-breaking-action",
            "c57b3d842a5c3f3b454756ef65305a50a587c5ba", // v1.1.4
        )
        .add_with(("input", "crates/proto/proto/"))
            .add_with(("against", "https://github.com/${GITHUB_REPOSITORY}.git#branch=${BUF_BASE_BRANCH},subdir=crates/proto/proto/"))
    }

    fn buf_lint() -> Step<Run> {
        named::bash("buf lint crates/proto/proto")
    }

    fn check_protobuf_formatting() -> Step<Run> {
        named::bash("buf format --diff --exit-code crates/proto/proto")
    }

    named::job(
        release_job(&[])
            .runs_on(runners::LINUX_MEDIUM)
            .add_env(("GIT_AUTHOR_NAME", "Protobuf Action"))
            .add_env(("GIT_AUTHOR_EMAIL", "ci@zed.dev"))
            .add_env(("GIT_COMMITTER_NAME", "Protobuf Action"))
            .add_env(("GIT_COMMITTER_EMAIL", "ci@zed.dev"))
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo().with_full_history())
            .add_step(ensure_fresh_merge())
            .add_step(bufbuild_setup_action())
            .add_step(bufbuild_breaking_action())
            .add_step(buf_lint())
            .add_step(check_protobuf_formatting()),
    )
}

fn miri_scheduler() -> NamedJob {
    fn install_miri() -> Step<Run> {
        // TODO: Unpin Miri after updating parking_lot_core to fix its futex argument types.
        // Nightly 2026-09-10 added stricter checks in rust-lang/rust#161734.
        named::bash(
            "rustup toolchain install nightly-2026-09-09 --profile minimal --component miri --component rust-src",
        )
    }

    fn clean_miri() -> Step<Run> {
        named::bash("cargo +nightly-2026-09-09 miri clean")
    }

    fn run_scheduler_tests_under_miri() -> Step<Run> {
        named::bash("cargo +nightly-2026-09-09 -q miri test -p scheduler")
    }

    named::job(
        release_job(&[])
            .runs_on(runners::LINUX_MEDIUM)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::setup_cargo_config(Platform::Linux))
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(install_miri())
            .add_step(clean_miri())
            .add_step(run_scheduler_tests_under_miri())
            .add_step(steps::cleanup_cargo_config(Platform::Linux)),
    )
}

fn doctests() -> NamedJob {
    fn run_doctests() -> Step<Run> {
        named::bash(indoc::indoc! {r#"
            cargo test --workspace --doc --no-fail-fast
        "#})
        .id("run_doctests")
    }

    named::job(use_clang(
        release_job(&[])
            .runs_on(runners::LINUX_DEFAULT)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .map(steps::install_linux_dependencies)
            .add_step(steps::setup_cargo_config(Platform::Linux))
            .add_step(steps::setup_sccache(Platform::Linux))
            .add_step(run_doctests())
            .add_step(steps::show_sccache_stats(Platform::Linux))
            .add_step(steps::cleanup_cargo_config(Platform::Linux)),
    ))
}

fn check_licenses() -> NamedJob {
    named::job(
        Job::default()
            .runs_on(runners::LINUX_SMALL)
            .add_step(steps::harden_runner())
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(steps::script("./script/check-licenses"))
            .add_step(steps::script("./script/generate-licenses")),
    )
}

pub(crate) fn check_scripts(harden: bool) -> NamedJob {
    fn download_actionlint() -> Step<Run> {
        named::bash(
            "bash <(curl https://raw.githubusercontent.com/rhysd/actionlint/main/scripts/download-actionlint.bash)",
        )
    }

    fn run_actionlint() -> Step<Run> {
        named::bash(r#""$ACTIONLINT_BIN" -color"#).add_env((
            "ACTIONLINT_BIN",
            "${{ steps.get_actionlint.outputs.executable }}",
        ))
    }

    fn run_shellcheck() -> Step<Run> {
        named::bash("./script/shellcheck-scripts error")
    }

    fn run_zizmor() -> Step<Use> {
        named::uses(
            "zizmorcore",
            "zizmor-action",
            "6599ee8b7a49aef6a770f63d261d214911a7ce02", // v0.6.0
        )
        .add_with(("advanced-security", false))
        .add_with(("min-severity", "high"))
        .add_with(("version", "latest"))
    }

    fn check_xtask_workflows() -> Step<Run> {
        named::bash(indoc::indoc! {r#"
            cargo xtask workflows
            if ! git diff --exit-code .github; then
              echo "Error: .github directory has uncommitted changes after running 'cargo xtask workflows'"
              echo "Please run 'cargo xtask workflows' locally and commit the changes"
              exit 1
            fi
        "#})
    }

    named::job(
        release_job(&[])
            .runs_on(runners::LINUX_LARGE)
            .when(harden, |this| this.add_step(steps::harden_runner()))
            .add_step(steps::checkout_repo())
            .add_step(run_shellcheck())
            .add_step(cache_rust_dependencies_namespace())
            .add_step(check_xtask_workflows())
            .add_step(download_actionlint().id("get_actionlint"))
            .add_step(run_actionlint())
            .add_step(run_zizmor()),
    )
}

fn extension_tests() -> NamedJob<UsesJob> {
    let job = Job::default()
        .needs(vec!["orchestrate".to_owned()])
        .cond(Expression::new(
            "needs.orchestrate.outputs.changed_extensions != '[]'",
        ))
        .permissions(Permissions::default().contents(Level::Read))
        .strategy(
            Strategy::default()
                .fail_fast(false)
                // TODO: Remove the limit. We currently need this to workaround the concurrency group issue
                // where different matrix jobs would be placed in the same concurrency group and thus cancelled.
                .max_parallel(1u32)
                .matrix(json!({
                    "extension": "${{ fromJson(needs.orchestrate.outputs.changed_extensions) }}"
                })),
        )
        .uses_local(".github/workflows/extension_tests.yml")
        .with(Input::default().add("working-directory", "${{ matrix.extension }}"));

    named::job(job)
}

fn build_freebsd_remote_server() -> NamedJob {
    named::job(
        super::run_bundling::setup_freebsd_cross_build(Job::default())
            .add_env(("CARGO_PROFILE_DEV_DEBUG", "0"))
            .add_step(named::bash("./script/build-remote-server-freebsd")),
    )
}
