mod tasks;
mod workspace;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    prelude::*,
};

#[derive(Parser)]
#[command(name = "cargo xtask")]
struct Args {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Runs `cargo clippy`.
    Clippy(tasks::clippy::ClippyArgs),
    Licenses(tasks::licenses::LicensesArgs),
    /// Checks that packages conform to a set of standards.
    PackageConformity(tasks::package_conformity::PackageConformityArgs),
    /// Runs the sandbox_linux NixOS VM tests.
    SandboxTests(tasks::sandbox_tests::SandboxTestsArgs),
    /// Downloads the pinned `webrtc-sys` release and configures `LK_CUSTOM_WEBRTC`.
    SetupWebrtc(tasks::setup_webrtc::SetupWebrtcArgs),
}

fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(Targets::new().with_default(LevelFilter::WARN)),
        )
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to initialize logging: {error}"))?;

    match args.command {
        CliCommand::Clippy(args) => tasks::clippy::run_clippy(args),
        CliCommand::Licenses(args) => tasks::licenses::run_licenses(args),
        CliCommand::PackageConformity(args) => {
            tasks::package_conformity::run_package_conformity(args)
        }
        CliCommand::SandboxTests(args) => tasks::sandbox_tests::run_sandbox_tests(args),
        CliCommand::SetupWebrtc(args) => tasks::setup_webrtc::run_setup_webrtc(args),
    }
}
