#![allow(clippy::disallowed_methods, reason = "build scripts are exempt")]
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    #[cfg(target_os = "linux")]
    if target_os == "linux" {
        // Add rpaths for libraries that webrtc-sys dlopens at runtime.
        // This is mostly required for hosts with non-standard SO installation
        // locations such as NixOS.
        let dlopened_libs = ["libva", "libva-drm", "egl"];

        let mut rpath_dirs = std::collections::BTreeSet::new();
        for lib in &dlopened_libs {
            if let Some(libdir) = pkg_config::get_variable(lib, "libdir").ok() {
                rpath_dirs.insert(libdir);
            } else {
                eprintln!("zed build.rs: {lib} not found in pkg-config's path");
            }
        }

        for dir in &rpath_dirs {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
        }
    }

    if target_os == "macos" {
        println!("cargo:rustc-env=MACOSX_DEPLOYMENT_TARGET=12.0");

        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ReplayKit");

        // Seems to be required to enable Swift concurrency
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");

        // Register exported Objective-C selectors, protocols, etc
        println!("cargo:rustc-link-arg=-Wl,-ObjC");

        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }

    // Populate git sha environment variable if git is available
    println!("cargo:rerun-if-changed=../../.git/logs/HEAD");
    println!(
        "cargo:rustc-env=TARGET={}",
        std::env::var("TARGET").unwrap()
    );

    let git_sha = match std::env::var("ZED_COMMIT_SHA").ok() {
        Some(git_sha) => {
            // In deterministic build environments such as Nix, we inject the commit sha into the build script.
            Some(git_sha)
        }
        None => {
            if let Some(output) = Command::new("git")
                .args(["rev-parse", "HEAD"])
                .output()
                .ok()
                && output.status.success()
            {
                let git_sha = String::from_utf8_lossy(&output.stdout);
                Some(git_sha.trim().to_string())
            } else {
                None
            }
        }
    };

    if let Some(git_sha) = git_sha {
        println!("cargo:rustc-env=ZED_COMMIT_SHA={git_sha}");

        if let Some(build_identifier) = option_env!("GITHUB_RUN_NUMBER") {
            println!("cargo:rustc-env=ZED_BUILD_ID={build_identifier}");
        }

        if let Ok(build_profile) = std::env::var("PROFILE")
            && build_profile == "release"
        {
            // This is currently the best way to make `cargo build ...`'s build script
            // to print something to stdout without extra verbosity.
            println!("cargo::warning=Info: using '{git_sha}' hash for ZED_COMMIT_SHA env var");
        }
    }

    if target_os == "windows" {
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // todo(windows): This is to avoid stack overflow. Remove it when solved.
            println!("cargo:rustc-link-arg=/stack:{}", 8 * 1024 * 1024);
            println!("cargo:rustc-link-arg=/DELAYLOAD:windowsperformancerecordercontrol");
            println!("cargo:rustc-link-lib=delayimp");
        }

        let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        if cfg!(windows)
            && matches!(target_arch.as_str(), "x86_64" | "aarch64")
            && let Err(error) = install_conpty(&target_arch)
        {
            println!("cargo::warning=Failed to install ConPTY: {error}");
        }

        println!("cargo:rerun-if-env-changed=RELEASE_CHANNEL");
        println!("cargo:rerun-if-env-changed=GITHUB_RUN_NUMBER");

        #[cfg(windows)]
        {
            windows_resources::compile(windows_resources::Target::Zed)
                .expect("failed to compile Windows resources");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    if matches!(target_os.as_str(), "linux" | "freebsd") {
        prepare_app_icon_x11();
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn icon_path() -> std::path::PathBuf {
    use std::str::FromStr;

    let release_channel = option_env!("RELEASE_CHANNEL").unwrap_or("dev");
    let channel = match release_channel {
        "stable" => "",
        "preview" => "-preview",
        "nightly" => "-nightly",
        "dev" => "-dev",
        _ => "-dev",
    };

    #[cfg(windows)]
    let icon = format!("resources/windows/app-icon{}.ico", channel);
    #[cfg(not(windows))]
    let icon = format!("resources/app-icon{}.png", channel);

    std::path::PathBuf::from_str(&icon).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn prepare_app_icon_x11() {
    use image::{ImageReader, imageops};
    use std::env;
    use std::path::Path;

    let out_dir = env::var("OUT_DIR").unwrap();

    let resized_image = ImageReader::open(icon_path())
        .unwrap()
        .decode()
        .unwrap()
        .resize(256, 256, imageops::FilterType::Lanczos3);

    // name should match include_bytes! call in src/zed.rs
    let icon_out_path = Path::new(&out_dir).join("app_icon.png");
    resized_image.save(&icon_out_path).expect("saving app icon");

    println!("cargo:rerun-if-env-changed=RELEASE_CHANNEL");
    println!("cargo:rerun-if-changed={}", icon_path().to_string_lossy());
}

const CONPTY_URL: &str = "https://github.com/microsoft/terminal/releases/download/v1.25.3131.0/Microsoft.Windows.Console.ConPTY.1.25.261109001.nupkg";

/// Places the ConPTY package's `conpty.dll` and `OpenConsole.exe` hosts beside the binaries.
fn install_conpty(target_arch: &str) -> Result<(), String> {
    let out_dir =
        PathBuf::from(std::env::var("OUT_DIR").map_err(|error| format!("OUT_DIR: {error}"))?);

    let target_dir = out_dir
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))
        .and_then(|build_dir| build_dir.parent())
        .ok_or_else(|| {
            format!(
                "cannot find the target directory above {}",
                out_dir.display()
            )
        })?;
    let nupkg_path = out_dir.join("conpty.nupkg.zip");
    let extract_dir = out_dir.join("conpty");

    let system32 = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32");

    run(Command::new(system32.join("curl.exe"))
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--output",
        ])
        .arg(&nupkg_path)
        .arg(CONPTY_URL))?;

    std::fs::create_dir_all(&extract_dir)
        .map_err(|error| format!("cannot create {}: {error}", extract_dir.display()))?;
    run(Command::new(system32.join("tar.exe"))
        .arg("-xf")
        .arg(&nupkg_path)
        .arg("-C")
        .arg(&extract_dir))?;

    let conpty_runtime = if target_arch == "x86_64" {
        "win-x64"
    } else {
        "win-arm64"
    };
    copy_file(
        &extract_dir
            .join("runtimes")
            .join(conpty_runtime)
            .join("native")
            .join("conpty.dll"),
        &target_dir.join("conpty.dll"),
    )?;

    for arch in ["x64", "arm64"] {
        let destination_dir = target_dir.join(arch);
        std::fs::create_dir_all(&destination_dir)
            .map_err(|error| format!("cannot create {}: {error}", destination_dir.display()))?;
        copy_file(
            &extract_dir
                .join("build")
                .join("native")
                .join("runtimes")
                .join(arch)
                .join("OpenConsole.exe"),
            &destination_dir.join("OpenConsole.exe"),
        )?;
    }

    Ok(())
}

fn run(command: &mut Command) -> Result<(), String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .output()
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    // A cargo warning ends at the first newline, so keep all of stderr on one line.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.lines().map(str::trim).collect::<Vec<_>>().join(" ");
    Err(format!("{program} failed ({}): {stderr}", output.status))
}

fn copy_file(source: &Path, destination: &Path) -> Result<(), String> {
    std::fs::copy(source, destination)
        .map(|_| ())
        .map_err(|error| {
            format!(
                "cannot copy {} to {}: {error}",
                source.display(),
                destination.display()
            )
        })
}
