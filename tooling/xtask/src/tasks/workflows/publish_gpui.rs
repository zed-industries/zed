use gh_workflow::*;
use indoc::{formatdoc, indoc};
use serde_json::json;

use super::{
    runners, steps,
    steps::{
        BotCommitStep, CommonPermissionSets, NamedJob, RepositoryTarget, TokenPermissions, named,
    },
    vars::{StepOutput, WorkflowInput},
};

const CRATES_IO_TOKEN: &str = "${{ secrets.GPUI_CRATES_IO_TOKEN }}";
const REPOSITORY: &str = "${{ matrix.release.repository }}";
const REVISION: &str = "${{ matrix.release.revision }}";
const REPOSITORY_NAME: &str = "${{ matrix.release.repo }}";
const CHECKOUT: &str = "source";
const TAG: &str = "${{ matrix.release.tag }}";
const BRANCH: &str = "${{ matrix.release.branch }}";

pub fn publish_gpui() -> Workflow {
    let bump = WorkflowInput::string("bump", Some("minor".to_owned()))
        .description("Version component to bump: major, minor, or patch");
    let version = WorkflowInput::string("version", None)
        .optional()
        .description("Explicit version to publish (optional; overrides bump)");
    let dry_run = WorkflowInput::bool("dry_run", Some(false))
        .description("Generate and upload the release plan without making release changes");
    let plan = plan(&bump, &version, &dry_run);
    let prepare = prepare(&plan, &dry_run);
    let publish = publish(&plan, &prepare);
    let update_owners = update_owners(&plan, &publish);
    named::workflow()
        .with_minimal_permissions()
        .on(Event::default().workflow_dispatch(
            WorkflowDispatch::default()
                .add_input(bump.name, bump.input())
                .add_input(version.name, version.input())
                .add_input(dry_run.name, dry_run.input()),
        ))
        .concurrency(Concurrency::new(Expression::new("publish-gpui")))
        .add_job(plan.name, plan.job)
        .add_job(prepare.name, prepare.job)
        .add_job(publish.name, publish.job)
        .add_job(update_owners.name, update_owners.job)
}

fn update_owners(plan: &NamedJob, publish: &NamedJob) -> NamedJob {
    named::job(
        Job::default()
            .needs([plan.name.clone(), publish.name.clone()])
            .cond(Expression::new(format!(
                "contains(fromJSON(needs.{}.outputs.crates).*.first_publish, true)",
                plan.name
            )))
            .runs_on(runners::LINUX_DEFAULT)
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(steps::download_artifact().artifact_name("gpui-release"))
            .add_step(
                named::bash("cargo xtask gpui invite-owners --plan release.json")
                    .add_env(("CARGO_REGISTRY_TOKEN", CRATES_IO_TOKEN)),
            ),
    )
}

fn plan(bump: &WorkflowInput, version: &WorkflowInput, dry_run: &WorkflowInput) -> NamedJob {
    let (authenticate, token) = steps::authenticate_as_zippy()
        .for_repository(RepositoryTarget::new("zed-industries", &[]))
        .with_permissions([(TokenPermissions::Metadata, Level::Read)])
        .into();
    let plan = named::bash(indoc! {r#"
        gpui_sha=$(git -C ../gpui rev-parse HEAD)
        registry_args=()
        if [[ "$DRY_RUN" == false ]]; then
            registry_args=(--update-registry)
        fi
        cargo xtask gpui plan --sha "$gpui_sha" --bump "$BUMP" ${VERSION:+--version "$VERSION"} \
            "${registry_args[@]}" --workflow-output "$GITHUB_OUTPUT"
        sed -n 's/^release_plan=//p' "$GITHUB_OUTPUT" > ../release.json
        test -s ../release.json
    "#})
    .id("plan")
    .working_directory("zed")
    .add_env(("BUMP", bump.to_string()))
    .add_env(("VERSION", version.to_string()))
    .add_env(("DRY_RUN", dry_run.to_string()))
    .add_env(("GH_TOKEN", token.to_string()))
    .add_env(("CARGO_REGISTRY_TOKEN", CRATES_IO_TOKEN));
    let repositories = StepOutput::new_unchecked(&plan, "repositories");
    let crates = StepOutput::new_unchecked(&plan, "crates");
    named::job(
        Job::default()
            .cond(Expression::new(
                "github.repository == 'zed-industries/zed' && github.ref == 'refs/heads/main'",
            ))
            .runs_on(runners::LINUX_DEFAULT)
            .outputs([
                ("repositories".to_owned(), repositories.to_string()),
                ("crates".to_owned(), crates.to_string()),
            ])
            .add_step(steps::checkout_repo().with_path("zed"))
            .add_step(
                steps::checkout_repo()
                    .with_repository(crate::tasks::gpui::GPUI_REPOSITORY)
                    .with_ref("main")
                    .with_path("gpui"),
            )
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(authenticate)
            .add_step(plan)
            .add_step(steps::upload_artifact("gpui-release", "release.json")),
    )
}

fn release_matrix(plan: &NamedJob, output: &str) -> Strategy {
    Strategy::default().matrix(json!({
        "release": format!("${{{{ fromJSON(needs.{}.outputs.{output}) }}}}", plan.name)
    }))
}

// Check every repository before publishing starts, then recheck before reusing a tag.
const CHECK_RELEASE_TAG: &str = indoc! {r#"
    existing_tag=$(git ls-remote --refs origin "refs/tags/$TAG" | cut -f1)
    if [[ -n "$existing_tag" ]]; then
        git fetch --depth 2 origin "$existing_tag"
        if [[ $(git rev-parse FETCH_HEAD^) != "$REVISION" ]]; then
            echo "Tag $TAG already exists in $REPOSITORY for a different revision" >&2
            exit 1
        fi
    fi
"#};

fn prepare(plan: &NamedJob, dry_run: &WorkflowInput) -> NamedJob {
    let (authenticate, token) = authenticate_repository(Level::Read);
    let script = named::bash(formatdoc! {r#"
        cd source
        {CHECK_RELEASE_TAG}
        cd ..
        cargo xtask gpui prepare --plan release.json --repository "$REPOSITORY" --checkout source
        git -C source diff --binary HEAD > release.patch
        test -s release.patch
    "#})
    .add_env(("TAG", TAG))
    .add_env(("REVISION", REVISION))
    .add_env(("REPOSITORY", REPOSITORY));
    named::job(
        Job::default()
            .needs([plan.name.clone()])
            .cond(Expression::new(format!("!{}", dry_run.expr())))
            .runs_on(runners::LINUX_DEFAULT)
            .strategy(release_matrix(plan, "repositories"))
            .add_step(steps::checkout_repo())
            .add_step(authenticate)
            .add_step(
                steps::checkout_repo()
                    .with_repository(REPOSITORY)
                    .with_ref("${{ !matrix.release.upstream && matrix.release.revision || '' }}")
                    .with_custom_fetch_depth("${{ matrix.release.upstream && '0' || '1' }}")
                    .with_path(CHECKOUT)
                    .with_token(&token),
            )
            .add_step(
                fetch_upstream().if_condition(Expression::new("matrix.release.upstream != null")),
            )
            .add_step(steps::cache_rust_dependencies_namespace())
            .add_step(steps::download_artifact().artifact_name("gpui-release"))
            .add_step(script)
            .add_step(steps::upload_artifact(prepared_artifact(), "release.patch")),
    )
}

fn prepared_artifact() -> String {
    format!("gpui-prepared-{REPOSITORY_NAME}")
}

fn publish(plan: &NamedJob, prepare: &NamedJob) -> NamedJob {
    let prepare_ref = Expression::new("matrix.release.prepare_ref");
    let (authenticate, token) = authenticate_repository(Level::Write);
    let checkout: Step<Use> = steps::checkout_repo()
        .with_repository(REPOSITORY)
        .with_path(CHECKOUT)
        .with_ref("${{ !matrix.release.prepare_ref && format('refs/tags/{0}', matrix.release.tag) || (!matrix.release.upstream && matrix.release.revision || '') }}")
        .with_custom_fetch_depth("${{ matrix.release.prepare_ref && matrix.release.upstream && '0' || '1' }}")
        .into();
    let patch: Step<Use> = steps::download_artifact()
        .artifact_name(prepared_artifact())
        .path("prepared")
        .into();
    let trust = Expression::new("!matrix.release.first_publish");
    let auth = named::uses(
        "rust-lang",
        "crates-io-auth-action",
        "3268eb413133e2960fa4ae0e963ca76380c54cd9", // v1.0.6
    )
    .id("crates-io")
    .if_condition(trust);
    let registry_token = StepOutput::new(&auth, "token");
    let (update_refs, tag_exists) = update_refs();
    let create_commit_and_tag = Expression::new(format!("{} == 'false'", tag_exists.expr()));
    let commit: Step<Use> =
        BotCommitStep::new(format!("Prepare {TAG} release"), BRANCH, &token).into();
    let commit = commit
        .add_with(("repository", REPOSITORY))
        .add_with((
            "workspace",
            format!("${{{{ github.workspace }}}}/{CHECKOUT}"),
        ))
        .add_with(("auto-stage", false))
        .add_with(("update-local", false))
        .add_with(("if-no-commit", "error"));
    let commit_sha = StepOutput::new(&commit, "commit");
    named::job(
        Job::default()
            .needs([plan.name.clone(), prepare.name.clone()])
            .runs_on("${{ matrix.release.runner }}")
            .strategy(
                release_matrix(plan, "crates")
                    .max_parallel(1u32)
                    .fail_fast(true),
            )
            .permissions(
                Permissions::default()
                    .contents(Level::Read)
                    .id_token(Level::Write),
            )
            .add_step(wait_for_crates_io_quota())
            .add_step(steps::checkout_repo().with_path("zed"))
            .add_step(authenticate.if_condition(prepare_ref.clone()))
            .add_step(checkout.add_with((
                "token",
                format!(
                    "${{{{ matrix.release.prepare_ref && {} || github.token }}}}",
                    token.expr()
                ),
            )))
            .add_step(
                steps::setup_linux()
                    .working_directory("zed")
                    .if_condition(Expression::new("runner.os == 'Linux'")),
            )
            .add_step(setup_toolchain())
            .add_step(fetch_upstream().if_condition(Expression::new(
                "matrix.release.prepare_ref && matrix.release.upstream != null",
            )))
            .add_step(patch.if_condition(prepare_ref.clone()))
            .add_step(update_refs.if_condition(prepare_ref))
            .add_step(commit.if_condition(create_commit_and_tag.clone()))
            .add_step(checkout_commit(&commit_sha).if_condition(create_commit_and_tag.clone()))
            .add_step(
                steps::create_ref_in_repository(
                    REPOSITORY,
                    steps::GitRef::tag(TAG),
                    &commit_sha,
                    &token,
                )
                .if_condition(create_commit_and_tag),
            )
            .add_step(auth)
            .add_step(publish_crate(&registry_token)),
    )
}

fn wait_for_crates_io_quota() -> Step<Run> {
    named::bash(indoc! {r#"
        echo "Waiting ${PUBLISH_WAIT_SECONDS}s to respect crates.io rate limits"
        sleep "$PUBLISH_WAIT_SECONDS"
    "#})
    .if_condition(Expression::new("matrix.release.publish_wait_seconds > 0"))
    .add_env((
        "PUBLISH_WAIT_SECONDS",
        "${{ matrix.release.publish_wait_seconds }}",
    ))
}

fn authenticate_repository(level: Level) -> (Step<Use>, StepOutput) {
    let write = level == Level::Write;
    let mut permissions = vec![(TokenPermissions::Contents, level)];
    if write {
        permissions.push((TokenPermissions::Workflows, Level::Write));
    }
    steps::authenticate_as_zippy()
        .for_repository(RepositoryTarget::new("zed-industries", &[REPOSITORY_NAME]))
        .with_permissions(permissions)
        .into()
}

fn fetch_upstream() -> Step<Run> {
    named::bash(indoc! {r#"
        if ! git cat-file -e "$REVISION^{commit}"; then
            git fetch --no-tags "https://github.com/$UPSTREAM.git" "$REVISION"
        fi
        git checkout --detach "$REVISION"
    "#})
    .working_directory(CHECKOUT)
    .add_env(("UPSTREAM", "${{ matrix.release.upstream }}"))
    .add_env(("REVISION", REVISION))
}

fn setup_toolchain() -> Step<Run> {
    named::bash(indoc! {r#"
        cargo --version
        toolchain=$(rustup show active-toolchain)
        echo "RUSTUP_TOOLCHAIN=${toolchain%% *}" >> "$GITHUB_ENV"
    "#})
    .working_directory("zed")
}

fn update_refs() -> (Step<Run>, StepOutput) {
    // Cross-repository dependencies must be on crates.io before Cargo can resolve
    // the lockfile, so finalize each repo just before publishing its first crate.
    let step = named::bash(formatdoc! {r#"
        {CHECK_RELEASE_TAG}
        git config core.autocrlf false
        if [[ -n "$existing_tag" ]]; then
            git reset --hard "$existing_tag"
            echo "tag_exists=true" >> "$GITHUB_OUTPUT"
            exit 0
        fi
        echo "tag_exists=false" >> "$GITHUB_OUTPUT"

        # The bot commits on the remote branch, so start it at the planned revision.
        branch="refs/heads/$RELEASE_BRANCH"
        previous=$(git ls-remote --refs origin "$branch" | cut -f1)
        git reset --hard
        git apply --index ../prepared/release.patch
        cargo update --workspace
        git add -f Cargo.lock
        git push --force-with-lease="$branch:$previous" origin "HEAD:$branch"
    "#})
    .id("update-refs")
    .working_directory(CHECKOUT)
    .add_env(("REPOSITORY", REPOSITORY))
    .add_env(("RELEASE_BRANCH", BRANCH))
    .add_env(("REVISION", REVISION))
    .add_env(("TAG", TAG));
    let tag_exists = StepOutput::new(&step, "tag_exists");
    (step, tag_exists)
}

fn checkout_commit(commit: &StepOutput) -> Step<Run> {
    named::bash(indoc! {r#"
        git fetch --depth 2 origin "$COMMIT"
        test "$(git rev-parse FETCH_HEAD^)" = "$REVISION"
        git diff --cached --exit-code "$COMMIT"
        git reset --hard "$COMMIT"
    "#})
    .working_directory(CHECKOUT)
    .add_env(("COMMIT", commit.to_string()))
    .add_env(("REVISION", REVISION))
}

fn publish_crate(token: &StepOutput) -> Step<Run> {
    named::bash(indoc! {r#"
        version=${TAG#gpui-}
        version=${version#v}
        if curl --fail --silent --output /dev/null -A "Zed GPUI releases" \
            "https://crates.io/api/v1/crates/$CRATE_NAME/$version"; then
            echo "$CRATE_NAME@$version is already published on crates.io; skipping"
            exit 0
        fi
        read -ra publish_args <<< "$PUBLISH_ARGS"
        cargo publish --manifest-path "$MANIFEST" -p "$CRATE_NAME" "${publish_args[@]}"
    "#})
    .working_directory(CHECKOUT)
    .add_env(("TAG", TAG))
    .add_env(("PUBLISH_ARGS", "${{ matrix.release.publish_args }}"))
    .add_env(("MANIFEST", "${{ matrix.release.manifest }}"))
    .add_env(("CRATE_NAME", "${{ matrix.release.name }}"))
    .add_env((
        "CARGO_REGISTRY_TOKEN",
        format!(
            "${{{{ matrix.release.first_publish && secrets.GPUI_CRATES_IO_TOKEN || {} }}}}",
            token.expr()
        ),
    ))
}
