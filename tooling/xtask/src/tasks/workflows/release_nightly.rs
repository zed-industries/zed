use crate::tasks::workflows::{
    nix_build::build_nix,
    release::{
        ReleaseBundleJobs, create_sentry_release, download_workflow_artifacts, notify_on_failure,
        prep_release_artifacts, publish_snap,
    },
    run_bundling::{
        build_static_bwrap, bundle_linux, bundle_mac, bundle_windows, set_release_channel,
    },
    run_tests::run_platform_tests_no_filter,
    runners::{Arch, Platform, ReleaseChannel},
    steps::{
        CommonJobConditions, CommonPermissionSets, DEFAULT_REPOSITORY_OWNER_GUARD, FluentBuilder,
        GitRef, NamedJob, RefSha, RepositoryTarget, TokenPermissions,
    },
};

use super::{runners, steps, steps::named, vars};
use gh_workflow::*;

/// Generates the release_nightly.yml workflow
pub fn release_nightly() -> Workflow {
    let (check_tag, skip) = check_nightly_tag();
    let mut tests = run_platform_tests_no_filter(Platform::Linux);
    tests.job = tests
        .job
        .needs([check_tag.name.clone()])
        .cond(Expression::new(format!(
            "{DEFAULT_REPOSITORY_OWNER_GUARD} && {} != 'true'",
            skip.expr()
        )));

    const NIGHTLY: Option<ReleaseChannel> = Some(ReleaseChannel::Nightly);

    let bundle = ReleaseBundleJobs {
        linux_aarch64: bundle_linux(Arch::AARCH64, NIGHTLY, true, &[&tests]),
        linux_x86_64: bundle_linux(Arch::X86_64, NIGHTLY, true, &[&tests]),
        bwrap_linux_aarch64: build_static_bwrap(Arch::AARCH64, &[&tests]),
        bwrap_linux_x86_64: build_static_bwrap(Arch::X86_64, &[&tests]),
        mac_aarch64: bundle_mac(Arch::AARCH64, NIGHTLY, &[&tests]),
        mac_x86_64: bundle_mac(Arch::X86_64, NIGHTLY, &[&tests]),
        windows_aarch64: bundle_windows(Arch::AARCH64, NIGHTLY, &[&tests]),
        windows_x86_64: bundle_windows(Arch::X86_64, NIGHTLY, &[&tests]),
    };

    let nix_linux_x86 = build_nix(Platform::Linux, Arch::X86_64, "default", None, &[&tests]);
    let nix_mac_arm = build_nix(Platform::Mac, Arch::AARCH64, "default", None, &[&tests]);
    let update_nightly_tag = update_nightly_tag_job(&bundle);
    fn download_nightly_tarball(arch: Arch) -> steps::DownloadArtifactStep {
        steps::download_artifact()
            .artifact_name(format!("zed-linux-{arch}.tar.gz"))
            .path("target/release")
    }

    let publish_snap = [Arch::X86_64, Arch::AARCH64].map(|arch| {
        publish_snap(arch, &[&update_nightly_tag], |job| {
            job.add_step(steps::checkout_repo())
                .add_step(set_release_channel(
                    Platform::Linux,
                    ReleaseChannel::Nightly,
                ))
                .add_step(download_nightly_tarball(arch))
        })
    });
    let notify_on_failure = notify_on_failure(
        &bundle
            .jobs()
            .into_iter()
            .chain(&publish_snap)
            .collect::<Vec<_>>(),
    );

    named::workflow()
        .with_minimal_permissions()
        .on(Event::default()
            // Fire twice a day at 02:00 and 14:00 UTC
            .schedule([Schedule::new("0 2,14 * * *")])
            .workflow_dispatch(WorkflowDispatch::default()))
        .concurrency(
            Concurrency::default()
                .group("release-nightly")
                .cancel_in_progress(true),
        )
        .add_env(("CARGO_TERM_COLOR", "always"))
        .add_env(("RUST_BACKTRACE", "1"))
        .map(|workflow| windows_cross(workflow, &tests, &update_nightly_tag))
        .add_job(check_tag.name, check_tag.job)
        .add_job(tests.name, tests.job)
        .map(|mut workflow| {
            for job in bundle.into_jobs() {
                workflow = workflow.add_job(job.name, job.job);
            }
            workflow
        })
        .add_job(nix_linux_x86.name, nix_linux_x86.job)
        .add_job(nix_mac_arm.name, nix_mac_arm.job)
        .add_job(update_nightly_tag.name, update_nightly_tag.job)
        .map(|workflow| {
            publish_snap.into_iter().fold(workflow, |workflow, job| {
                workflow.add_job(job.name, job.job)
            })
        })
        .add_job(notify_on_failure.name, notify_on_failure.job)
}

fn windows_cross(mut workflow: Workflow, tests: &NamedJob, published: &NamedJob) -> Workflow {
    // Cross jobs are not part of ReleaseBundleJobs or its failure notifications.
    let optional_job = |dependencies: &[&NamedJob]| {
        steps::dependant_job(dependencies)
            .cond(Expression::new(
                "github.repository == 'zed-industries/zed' && github.ref == 'refs/heads/main' && vars.WINDOWS_CROSS_NIGHTLY == 'true'",
            ))
            .continue_on_error(true)
    };
    let reserve = NamedJob {
        name: "reserve_windows_cross".to_owned(),
        job: optional_job(&[tests])
            .runs_on("ubuntu-24.04")
            .timeout_minutes(5u32)
            .permissions(Permissions::default().id_token(Level::Write))
            .outputs([
                ("attempt".to_owned(), "${{ github.run_attempt }}".to_owned()),
                ("routes".to_owned(), "${{ steps.fleet.outputs.routes || '{}' }}".to_owned()),
            ])
            .add_step(
                Step::new("Reserve single-use release runners")
                    .run(indoc::indoc! {r#"
                        set -euo pipefail
                        controller=https://build-fleet.zed.dev
                        jobs='["x86_64-pc-windows-msvc","aarch64-pc-windows-msvc"]'
                        if token=$(curl -fsS --max-time 4 -H "Authorization: Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
                            "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=$controller" | jq -er .value) &&
                          echo "::add-mask::$token" &&
                          routes=$(curl -fsS --max-time 8 -H "Authorization: Bearer $token" \
                            -H 'Content-Type: application/json' -d "{\"jobs\":$jobs}" "$controller/placements" |
                            jq -ces --argjson jobs "$jobs" '
                              select(length == 1) | .[0] | select(type == "object" and (keys - $jobs == []))
                              | select(all(.[]; type == "string" and test("^zed-fleet-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}\\z")))
                              | select(length == ([.[]] | unique | length))
                              | map_values({group:"Zed Release", labels:.})'); then
                          echo "routes=$routes" >> "$GITHUB_OUTPUT"
                        else
                          echo "::warning::Could not reserve release runners; using Namespace"
                        fi
                    "#})
                    .id("fleet")
                    .if_condition(Expression::new("vars.BUILD_FLEET_RELEASE == 'true'"))
                    // The workflow's default shell traces expanded tokens.
                    .shell("bash"),
            ),
    };
    let checkout =
        || Step::<Use>::from(steps::checkout_repo()).add_with(("persist-credentials", false));
    for arch in [Arch::X86_64, Arch::AARCH64] {
        let target = format!("{arch}-pc-windows-msvc");
        let path = format!("target/{target}/release");
        let upload = steps::upload_artifact(
            format!("windows-cross-{arch}-${{{{ github.run_attempt }}}}"),
            format!("{path}/*.exe\n{path}/explorer_command.dll\n{path}/*.pdb\n{path}/version.txt"),
        )
        .if_no_files_found(steps::IfNoFilesFound::Error)
        .retention_days(1);
        let build = NamedJob {
            name: format!("build_windows_cross_{arch}"),
            job: optional_job(&[&reserve])
                // Partial reruns can't reuse another attempt's single-use VM.
                .runs_on(format!(
                    "${{{{ github.run_attempt == needs.reserve_windows_cross.outputs.attempt && fromJSON(needs.reserve_windows_cross.outputs.routes || '{{}}')['{target}'] || 'namespace-profile-cloud-large' }}}}"
                ))
                .timeout_minutes(90u32)
                .outputs([("artifact".to_owned(), "${{ steps.upload.outputs.artifact-id }}".to_owned())])
                .add_step(checkout())
                // Pin the DLL export fix until it's in a Corgi release.
                .add_step(Step::<Use>::from(steps::checkout_repo()
                    .with_repository("zed-industries/corgi")
                    .with_ref("d79d75a493203a99bd18bd475fc4bba1c8455883")
                    .with_path("builder")).add_with(("persist-credentials", false)))
                .add_step(set_release_channel(Platform::Linux, ReleaseChannel::Nightly))
                .add_step(Step::new("Prepare Windows SDK and licenses")
                    .run("bash script/build-windows-nightly prepare").shell("bash"))
                .add_step(Step::new("Cross-compile and verify release binaries and symbols")
                    .run(format!("bash script/build-windows-nightly {arch}"))
                    .shell("bash")
                    .envs(vars::bundle_envs(Platform::Linux)))
                .add_step(Step::<Use>::from(upload).id("upload").add_with(("compression-level", 1))),
        };
        // Wait for native publication, never the reverse. Send the signed installer
        // straight to the Nightly bucket, not back to public Actions storage.
        let artifact = format!("${{{{ needs.{}.outputs.artifact }}}}", build.name);
        let package = optional_job(&[&build, published])
            .runs_on("windows-2025")
            .timeout_minutes(35u32)
            .add_env(("ARCH", arch.to_string()))
            .add_step(checkout())
            .add_step(Step::new("Require a completed cross build")
                .run("if ($env:ARTIFACT_ID -notmatch '^\\d+$') { throw 'Missing cross build' }")
                .shell("pwsh")
                .add_env(("ARTIFACT_ID", artifact.clone())))
            .add_step(Step::<Use>::from(steps::download_artifact().path(&path))
                .add_with(("artifact-ids", artifact))
                .add_with(("merge-multiple", true)))
            .add_step(Step::new("Install Trusted Signing for PowerShell and Inno Setup")
                .run(indoc::indoc! {r#"
                    $archive = "$env:RUNNER_TEMP\TrustedSigning.zip"
                    Invoke-WebRequest https://www.powershellgallery.com/api/v2/package/TrustedSigning/0.5.8 -OutFile $archive
                    $hash = [Convert]::ToBase64String([Convert]::FromHexString((Get-FileHash $archive -Algorithm SHA512).Hash))
                    if ($hash -cne 'h3QX13+As/6i8v7rSUhgDWg033GklH5JiVLGFV0Rl3CipfT6/0XQPqEhI2uOogGTFkxiqXOTCeQc4zTSt2v6KQ==') {
                        throw 'TrustedSigning checksum mismatch'
                    }
                    Expand-Archive $archive "$env:ProgramFiles\WindowsPowerShell\Modules\TrustedSigning\0.5.8"
                    Set-Content crates/zed/RELEASE_CHANNEL nightly
                "#}).shell("pwsh"))
            .add_step(steps::setup_sentry())
            .add_step(Step::new("Sign, package and upload symbols")
                .run("./script/bundle-windows.ps1 -Architecture $env:ARCH -PrebuiltNightly")
                .shell("pwsh")
                .envs(vars::with_windows_signing(Env::default()))
                .add_env(("SENTRY_AUTH_TOKEN", vars::SENTRY_AUTH_TOKEN)))
            .add_step(Step::new("Publish only the opt-in installer")
                .run("bash script/upload-nightly --windows-cross \"$ARCH\"")
                .shell("bash")
                .add_env(("DIGITALOCEAN_SPACES_ACCESS_KEY", vars::DIGITALOCEAN_SPACES_ACCESS_KEY))
                .add_env(("DIGITALOCEAN_SPACES_SECRET_KEY", vars::DIGITALOCEAN_SPACES_SECRET_KEY)));
        workflow = workflow
            .add_job(build.name, build.job)
            .add_job(format!("publish_windows_cross_{arch}"), package);
    }
    workflow.add_job(reserve.name, reserve.job)
}

fn check_nightly_tag() -> (NamedJob, vars::JobOutput) {
    let step = named::bash(indoc::indoc! {r#"
        NIGHTLY_SHA=$(git rev-parse "nightly" 2>/dev/null || echo "")
        if [ "$NIGHTLY_SHA" = "$GITHUB_SHA" ]; then
            echo "Nightly tag already points to current commit. Skipping."
            echo "skip=true" >> "$GITHUB_OUTPUT"
        else
            echo "skip=false" >> "$GITHUB_OUTPUT"
        fi
    "#})
    .id("check");

    let skip_output = vars::StepOutput::new(&step, "skip");

    let job = release_job(&[])
        .runs_on(runners::LINUX_SMALL)
        .timeout_minutes(5u32)
        .outputs([("skip".to_owned(), skip_output.to_string())])
        .add_step(steps::checkout_repo().with_fetch_tags())
        .add_step(step);

    let job = named::job(job);
    let skip = skip_output.as_job_output(&job);
    (job, skip)
}

fn release_job(deps: &[&NamedJob]) -> Job {
    let job = Job::default()
        .with_repository_owner_guard()
        .timeout_minutes(60u32);
    if deps.len() > 0 {
        job.needs(deps.iter().map(|j| j.name.clone()).collect::<Vec<_>>())
    } else {
        job
    }
}

fn update_nightly_tag_job(bundle: &ReleaseBundleJobs) -> NamedJob {
    let (authenticate, token) = steps::authenticate_as_zippy()
        .for_repository(RepositoryTarget::current())
        .with_permissions([(TokenPermissions::Contents, Level::Write)])
        .into();

    NamedJob {
        name: "update_nightly_tag".to_owned(),
        job: steps::release_job(&bundle.jobs())
            .runs_on(runners::LINUX_MEDIUM)
            .add_step(authenticate)
            .add_step(steps::checkout_repo().with_fetch_tags())
            // Exclude the large cross-build inputs and PDBs from native publishing.
            .add_step(
                Step::<Use>::from(download_workflow_artifacts())
                    .add_with(("pattern", format!("{{{}}}", vars::assets::all().join(",")))),
            )
            .add_step(steps::script("ls -lR ./artifacts"))
            .add_step(prep_release_artifacts())
            .add_step(
                steps::script("./script/upload-nightly")
                    .add_env((
                        "DIGITALOCEAN_SPACES_ACCESS_KEY",
                        vars::DIGITALOCEAN_SPACES_ACCESS_KEY,
                    ))
                    .add_env((
                        "DIGITALOCEAN_SPACES_SECRET_KEY",
                        vars::DIGITALOCEAN_SPACES_SECRET_KEY,
                    )),
            )
            .add_step(steps::update_ref(
                GitRef::tag("nightly"),
                RefSha::Context,
                &token,
                true,
            ))
            .add_step(create_sentry_release()),
    }
}
