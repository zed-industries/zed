use std::path::Path;

use crate::tasks::workflows::{
    release::ReleaseBundleJobs,
    runners::{Arch, Platform, ReleaseChannel},
    steps::{
        CommonPermissionSets, FluentBuilder, IfNoFilesFound, NamedJob, UploadArtifactStep,
        dependant_job, named,
    },
    vars::{self, assets, bundle_envs},
};

use super::{runners, steps};
use gh_workflow::*;
use indoc::indoc;

pub fn run_bundling() -> Workflow {
    let bundle = ReleaseBundleJobs {
        freebsd_x86_64: bundle_freebsd(None, &[]),
        linux_aarch64: bundle_linux(Arch::AARCH64, None, false, &[]),
        linux_x86_64: bundle_linux(Arch::X86_64, None, false, &[]),
        bwrap_linux_aarch64: build_static_bwrap(Arch::AARCH64, &[]),
        bwrap_linux_x86_64: build_static_bwrap(Arch::X86_64, &[]),
        mac_aarch64: bundle_mac(Arch::AARCH64, None, &[]),
        mac_x86_64: bundle_mac(Arch::X86_64, None, &[]),
        windows_aarch64: bundle_windows(Arch::AARCH64, None, &[]),
        windows_x86_64: bundle_windows(Arch::X86_64, None, &[]),
    };
    named::workflow()
        .with_minimal_permissions()
        .on(Event::default().pull_request(
            PullRequest::default().types([PullRequestType::Labeled, PullRequestType::Synchronize]),
        ))
        .concurrency(
            Concurrency::new(Expression::new(
                "${{ github.workflow }}-${{ github.head_ref || github.ref }}",
            ))
            .cancel_in_progress(true),
        )
        .add_env(("CARGO_TERM_COLOR", "always"))
        .add_env(("RUST_BACKTRACE", "1"))
        .map(|mut workflow| {
            for job in bundle.into_jobs() {
                workflow = workflow.add_job(job.name, job.job);
            }
            workflow
        })
}

fn bundle_job(deps: &[&NamedJob]) -> Job {
    dependant_job(deps)
        .when(deps.len() == 0, |job|
            job.cond(Expression::new(
                indoc! {
                    r#"(github.event.action == 'labeled' && github.event.label.name == 'run-bundling') ||
                    (github.event.action == 'synchronize' && contains(github.event.pull_request.labels.*.name, 'run-bundling'))"#,
                })))
        .timeout_minutes(60u32)
}

pub(crate) fn bundle_mac(
    arch: Arch,
    release_channel: Option<ReleaseChannel>,
    deps: &[&NamedJob],
) -> NamedJob {
    pub fn print_macos_toolchain() -> Step<Run> {
        named::bash(indoc! {r#"
            sw_vers
            xcode-select -p
            xcodebuild -version
            xcrun --sdk macosx --show-sdk-version
            xcrun --sdk macosx --show-sdk-path
            xcrun clang --version
            printf 'DEVELOPER_DIR=%s\n' "${DEVELOPER_DIR-<unset>}"
            printf 'SDKROOT=%s\n' "${SDKROOT-<unset>}"
            printf 'MACOSX_DEPLOYMENT_TARGET=%s\n' "${MACOSX_DEPLOYMENT_TARGET-<unset>}"
        "#})
    }

    pub fn bundle_mac(arch: Arch) -> Step<Run> {
        let target = Platform::Mac.target_triple(arch);
        named::bash(&format!("./script/bundle-mac {target}"))
    }
    let platform = Platform::Mac;
    let target = platform.target_triple(arch);
    let artifact_name = match arch {
        Arch::X86_64 => assets::MAC_X86_64,
        Arch::AARCH64 => assets::MAC_AARCH64,
    };
    let remote_server_artifact_name = match arch {
        Arch::X86_64 => assets::REMOTE_SERVER_MAC_X86_64,
        Arch::AARCH64 => assets::REMOTE_SERVER_MAC_AARCH64,
    };
    NamedJob {
        name: format!("bundle_mac_{arch}"),
        job: bundle_job(deps)
            .runs_on(runners::MAC_BUNDLER)
            .envs(bundle_envs(platform))
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .when_some(release_channel, |job, release_channel| {
                job.add_step(set_release_channel(platform, release_channel))
            })
            .add_step(steps::setup_node())
            .add_step(steps::setup_sentry())
            .add_step(steps::clear_target_dir_if_large(runners::Platform::Mac))
            .add_step(print_macos_toolchain())
            .add_step(bundle_mac(arch))
            .add_step(upload_artifact(&format!(
                "target/{target}/release/{artifact_name}"
            )))
            .add_step(upload_artifact(&format!(
                "target/{remote_server_artifact_name}"
            ))),
    }
}

pub fn upload_artifact(path: &str) -> UploadArtifactStep {
    let name = Path::new(path).file_name().unwrap().to_str().unwrap();
    steps::upload_artifact(name, path).if_no_files_found(IfNoFilesFound::Error)
}

pub(crate) fn build_static_bwrap(arch: Arch, deps: &[&NamedJob]) -> NamedJob {
    let artifact_name = match arch {
        Arch::X86_64 => assets::BWRAP_LINUX_X86_64,
        Arch::AARCH64 => assets::BWRAP_LINUX_AARCH64,
    };
    let binary_name = artifact_name
        .strip_suffix(".gz")
        .expect("static bwrap artifact name should end in .gz");
    let copy_artifact = indoc::formatdoc! {r#"
        cp result/bin/bwrap {binary_name}
        chmod 755 {binary_name}
        gzip -f --stdout --best {binary_name} > {artifact_name}
    "#};

    NamedJob {
        name: format!("build_static_bwrap_linux_{arch}"),
        job: bundle_job(deps)
            .runs_on(arch.linux_bundler())
            .timeout_minutes(60u32)
            .add_step(steps::cache_nix_dependencies_namespace())
            .add_step(
                named::uses(
                    "cachix",
                    "install-nix-action",
                    "02a151ada4993995686f9ed4f1be7cfbb229e56f", // v31
                )
                .add_with(("github_access_token", vars::GITHUB_TOKEN)),
            )
            .add_step(
                named::uses(
                    "cachix",
                    "cachix-action",
                    "0fc020193b5a1fa3ac4575aa3a7d3aa6a35435ad", // v16
                )
                .add_with(("name", "zed"))
                .add_with(("authToken", vars::CACHIX_AUTH_TOKEN))
                .add_with(("cachixArgs", "-v")),
            )
            .add_step(named::bash("nix build nixpkgs#pkgsStatic.bubblewrap -L"))
            .add_step(named::bash(&copy_artifact))
            .add_step(upload_artifact(artifact_name)),
    }
}

pub(crate) fn bundle_linux(
    arch: Arch,
    release_channel: Option<ReleaseChannel>,
    require_sentry: bool,
    deps: &[&NamedJob],
) -> NamedJob {
    let platform = Platform::Linux;
    let artifact_name = match arch {
        Arch::X86_64 => assets::LINUX_X86_64,
        Arch::AARCH64 => assets::LINUX_AARCH64,
    };
    let remote_server_artifact_name = match arch {
        Arch::X86_64 => assets::REMOTE_SERVER_LINUX_X86_64,
        Arch::AARCH64 => assets::REMOTE_SERVER_LINUX_AARCH64,
    };
    NamedJob {
        name: format!("bundle_linux_{arch}"),
        job: bundle_job(deps)
            .runs_on(arch.linux_bundler())
            .envs(bundle_envs(platform))
            .add_env(Env::new("CC", "clang-18"))
            .add_env(Env::new("CXX", "clang++-18"))
            .add_env(Env::new("LLD", "/usr/bin/ld.lld-18"))
            .add_step(steps::checkout_repo())
            .add_step(steps::cache_rust_dependencies_namespace())
            .when_some(release_channel, |job, release_channel| {
                job.add_step(set_release_channel(platform, release_channel))
            })
            .add_step(steps::setup_sentry())
            .map(steps::install_linux_dependencies)
            .add_step(steps::script(if require_sentry {
                "./script/bundle-linux --require-sentry"
            } else {
                "./script/bundle-linux"
            }))
            .add_step(upload_artifact(&format!("target/release/{artifact_name}")))
            .add_step(upload_artifact(&format!(
                "target/{remote_server_artifact_name}"
            ))),
    }
}

pub(crate) fn bundle_windows(
    arch: Arch,
    release_channel: Option<ReleaseChannel>,
    deps: &[&NamedJob],
) -> NamedJob {
    let platform = Platform::Windows;
    pub fn bundle_windows(arch: Arch) -> Step<Run> {
        let step = match arch {
            Arch::X86_64 => named::pwsh("script/bundle-windows.ps1 -Architecture x86_64"),
            Arch::AARCH64 => named::pwsh("script/bundle-windows.ps1 -Architecture aarch64"),
        };
        step.working_directory("${{ env.ZED_WORKSPACE }}")
    }
    let artifact_name = match arch {
        Arch::X86_64 => assets::WINDOWS_X86_64,
        Arch::AARCH64 => assets::WINDOWS_AARCH64,
    };
    let remote_server_artifact_name = match arch {
        Arch::X86_64 => assets::REMOTE_SERVER_WINDOWS_X86_64,
        Arch::AARCH64 => assets::REMOTE_SERVER_WINDOWS_AARCH64,
    };
    NamedJob {
        name: format!("bundle_windows_{arch}"),
        job: bundle_job(deps)
            .runs_on(runners::WINDOWS_DEFAULT)
            .envs(bundle_envs(platform))
            .add_step(steps::checkout_repo())
            .when_some(release_channel, |job, release_channel| {
                job.add_step(set_release_channel(platform, release_channel))
            })
            .add_step(steps::setup_sentry())
            .add_step(steps::clear_target_dir_if_large(platform))
            .add_step(bundle_windows(arch))
            .add_step(upload_artifact(&format!("target/{artifact_name}")))
            .add_step(upload_artifact(&format!(
                "target/{remote_server_artifact_name}"
            ))),
    }
}

pub(crate) fn set_release_channel(
    platform: Platform,
    release_channel: ReleaseChannel,
) -> Step<Run> {
    match release_channel {
        ReleaseChannel::Nightly => set_release_channel_to_nightly(platform),
    }
}

fn set_release_channel_to_nightly(platform: Platform) -> Step<Run> {
    match platform {
        Platform::Linux | Platform::Mac => named::bash(indoc::indoc! {r#"
            set -eu
            version=$(git rev-parse --short HEAD)
            echo "Publishing version: ${version} on release channel nightly"
            echo "nightly" > crates/zed/RELEASE_CHANNEL
        "#}),
        Platform::Windows => named::pwsh(indoc::indoc! {r#"
            $ErrorActionPreference = "Stop"
            $version = git rev-parse --short HEAD
            Write-Host "Publishing version: $version on release channel nightly"
            "nightly" | Set-Content -Path "crates/zed/RELEASE_CHANNEL"
        "#})
        .working_directory("${{ env.ZED_WORKSPACE }}"),
    }
}

pub(crate) fn setup_freebsd_cross_build(job: Job) -> Job {
    job
        .runs_on(runners::LINUX_LARGE)
        .timeout_minutes(180u32)
        .add_step(steps::harden_runner())
        .add_step(steps::checkout_repo())
        .add_step(steps::cache_rust_dependencies_namespace())
        // TODO: Cache Zig build outputs to avoid rebuilding native dependencies.
        .add_step(
            named::bash(r#"echo "FREEBSD_SYSROOT=$GITHUB_WORKSPACE/target/freebsd-sysroot-$SYSROOT_CACHE_KEY" >> "$GITHUB_ENV""#)
                // Version the cache path by the pinned archive checksum and extraction recipe.
                .add_env(("SYSROOT_CACHE_KEY", "${{ hashFiles('script/build-remote-server-freebsd') }}")),
        )
        .add_step(
            Step::new("Cache FreeBSD sysroot")
                .uses(
                    "namespacelabs",
                    "nscloud-cache-action",
                    "a90bb5d4b27522ce881c6e98eebd7d7e6d1653f9", // v1
                )
                .add_with(("path", "${{ env.FREEBSD_SYSROOT }}")),
        )
        .add_step(named::bash("sudo apt-get update && sudo apt-get install -y cmake ninja-build protobuf-compiler jq"))
        .add_step(named::bash(indoc! {r#"
            tools_directory="$RUNNER_TEMP/freebsd-build-tools"
            mkdir -p "$tools_directory/cargo-zigbuild" "$tools_directory/zig"
            curl --fail --location --retry 3 https://github.com/rust-cross/cargo-zigbuild/releases/download/v0.22.1/cargo-zigbuild-x86_64-unknown-linux-musl.tar.xz -o "$tools_directory/cargo-zigbuild.tar.xz"
            echo "b18ca96a420b4fce29cd397308289b1f34298ca9d425daa0b4450fc95ee3260b  $tools_directory/cargo-zigbuild.tar.xz" | sha256sum --check
            curl --fail --location --retry 3 https://ziglang.org/download/0.14.0/zig-linux-x86_64-0.14.0.tar.xz -o "$tools_directory/zig.tar.xz"
            echo "473ec26806133cf4d1918caf1a410f8403a13d979726a9045b421b685031a982  $tools_directory/zig.tar.xz" | sha256sum --check
            tar -xJf "$tools_directory/cargo-zigbuild.tar.xz" -C "$tools_directory/cargo-zigbuild" --strip-components=1
            tar -xJf "$tools_directory/zig.tar.xz" -C "$tools_directory/zig" --strip-components=1
            echo "$tools_directory/cargo-zigbuild" >> "$GITHUB_PATH"
            echo "$tools_directory/zig" >> "$GITHUB_PATH"
            rustup target add x86_64-unknown-freebsd
        "#}))
}

pub(crate) fn bundle_freebsd(
    release_channel: Option<ReleaseChannel>,
    deps: &[&NamedJob],
) -> NamedJob {
    named::job(
        setup_freebsd_cross_build(bundle_job(deps))
            .when_some(release_channel, |job, release_channel| {
                job.add_step(set_release_channel(Platform::Linux, release_channel))
            })
            .add_step(named::bash(
                "./script/build-remote-server-freebsd --release",
            ))
            .add_step(upload_artifact(&format!(
                "target/{}",
                assets::REMOTE_SERVER_FREEBSD_X86_64
            ))),
    )
}
