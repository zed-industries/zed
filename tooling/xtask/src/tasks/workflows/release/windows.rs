use gh_workflow::{
    Env, Expression, Input, Job, Level, Permissions, Secrets, Step, Use, UsesJob, Workflow,
};

use crate::tasks::workflows::{
    run_bundling::upload_windows_bundle,
    runners::{Arch, Platform, ReleaseChannel},
    steps::{self, FluentBuilder, NamedJob},
    vars,
};

const NIGHTLY: &str = "native";
const PREVIEW: &str = "native";
const STABLE: &str = "native";

// The fleet controller and the Zed Release runner group must authorize this exact workflow revision.
const BUILDER_REVISION: &str = "62e2c49adb55cf69fb547fa6d0851c02a85ee44c";

fn build(checks: &[&NamedJob], builder: &str) -> Job<UsesJob> {
    steps::dependant_job(checks)
        .permissions(
            Permissions::default()
                .contents(Level::Read)
                .id_token(Level::Write),
        )
        .uses(
            "zed-industries",
            "zed",
            ".github/workflows/windows-release-build.yml",
            BUILDER_REVISION,
        )
        .with(Input::default().add("builder", builder))
        .secrets(
            Secrets::default()
                .add("ZED_CLIENT_CHECKSUM_SEED", vars::ZED_CLIENT_CHECKSUM_SEED)
                .add(
                    "ZED_SENTRY_MINIDUMP_ENDPOINT",
                    vars::ZED_SENTRY_MINIDUMP_ENDPOINT,
                ),
        )
}

pub(crate) fn prepare(
    mut workflow: Workflow,
    checks: &[&NamedJob],
    nightly_publisher: Option<&NamedJob>,
) -> Workflow {
    let default = if nightly_publisher.is_some() {
        format!("'{NIGHTLY}'")
    } else {
        format!("(endsWith(github.ref_name, '-pre') && '{PREVIEW}' || '{STABLE}')")
    };
    // Freeze the choice once per run, including on partial reruns. An override can
    // only restore native builds, never opt a channel into cross-compilation.
    let builder =
        format!("${{{{ vars.WINDOWS_FORCE_NATIVE == 'true' && 'native' || {default} }}}}");
    workflow = workflow.add_job("prepare_windows", build(checks, &builder));

    if let Some(published) = nightly_publisher {
        // A slow or failed shadow build must never hold up the canonical publisher.
        let enabled = format!(
            "github.repository == 'zed-industries/zed' && github.ref == 'refs/heads/main' && \
             '{NIGHTLY}' == 'native' && vars.WINDOWS_CROSS_NIGHTLY == 'true' && vars.WINDOWS_FORCE_NATIVE != 'true'"
        );
        workflow = workflow.add_job(
            "shadow_windows",
            build(checks, "shadow").cond(Expression::new(enabled)),
        );
        for arch in [Arch::X86_64, Arch::AARCH64] {
            let job = steps::dependant_job(&[published])
                .add_need("shadow_windows")
                .runs_on("windows-2025")
                .timeout_minutes(35u32)
                .continue_on_error(true);
            let package = package(job, arch, Some(ReleaseChannel::Nightly), true).add_step(
                Step::new("Publish only the opt-in installer")
                    .run("bash script/upload-nightly --windows-cross \"$ARCH\"")
                    .shell("bash")
                    .add_env((
                        "DIGITALOCEAN_SPACES_ACCESS_KEY",
                        vars::DIGITALOCEAN_SPACES_ACCESS_KEY,
                    ))
                    .add_env((
                        "DIGITALOCEAN_SPACES_SECRET_KEY",
                        vars::DIGITALOCEAN_SPACES_SECRET_KEY,
                    )),
            );
            workflow = workflow.add_job(format!("publish_windows_cross_{arch}"), package);
        }
    }
    workflow
}

pub(crate) fn bundle(arch: Arch, channel: Option<ReleaseChannel>) -> NamedJob {
    let job = Job::default()
        .add_need("prepare_windows")
        .runs_on("${{ needs.prepare_windows.outputs.builder == 'native' && 'self-32vcpu-windows-2022' || 'windows-2025' }}")
        .timeout_minutes(60u32);
    upload_windows_bundle(package(job, arch, channel, false), arch)
}

fn package(job: Job, arch: Arch, channel: Option<ReleaseChannel>, shadow: bool) -> Job {
    let source = if shadow {
        "shadow_windows"
    } else {
        "prepare_windows"
    };
    let artifact = format!("${{{{ needs.{source}.outputs.{arch} }}}}");
    let prebuilt = || Expression::new("env.BUILDER != 'native'");
    let native = || Expression::new("env.BUILDER == 'native'");
    let flags = if shadow {
        "-PrebuiltRelease -Shadow"
    } else {
        "-PrebuiltRelease"
    };
    job.add_env(("ARCH", arch.to_string()))
        .add_env(("BUILDER", format!("${{{{ needs.{source}.outputs.builder }}}}")))
        .add_step(Step::<Use>::from(steps::checkout_repo()).add_with(("persist-credentials", false)))
        .when_some(channel, |job, ReleaseChannel::Nightly| {
            job.add_step(Step::new("Set Nightly channel")
                .run("Set-Content crates/zed/RELEASE_CHANNEL nightly").shell("pwsh"))
        })
        .add_step(Step::new("Require a completed cross build")
            .run("if ($env:ARTIFACT_ID -notmatch '^\\d+$') { throw 'Missing cross build' }")
            .if_condition(prebuilt())
            .shell("pwsh")
            .add_env(("ARTIFACT_ID", artifact.clone())))
        .add_step(Step::<Use>::from(steps::download_artifact().path(&format!("target/{arch}-pc-windows-msvc/release")))
            .if_condition(prebuilt())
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
            "#}).shell("pwsh").if_condition(prebuilt()))
        .add_step(steps::setup_sentry())
        .when(!shadow, |job| {
            job.add_step(steps::clear_target_dir_if_large(Platform::Windows).if_condition(native()))
                .add_step(Step::new("Build and sign natively")
                    .run("./script/bundle-windows.ps1 -Architecture $env:ARCH")
                    .if_condition(native())
                    .shell("pwsh")
                    .working_directory("${{ env.ZED_WORKSPACE }}")
                    .envs(vars::bundle_envs(Platform::Windows)))
        })
        .add_step(Step::new("Sign, package and upload symbols")
            .run(format!("./script/bundle-windows.ps1 -Architecture $env:ARCH {flags}"))
            .if_condition(prebuilt())
            .shell("pwsh")
            .envs(vars::with_windows_signing(Env::default()))
            .add_env(("SENTRY_AUTH_TOKEN", vars::SENTRY_AUTH_TOKEN)))
}
