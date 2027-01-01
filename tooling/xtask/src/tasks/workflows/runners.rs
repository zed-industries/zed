pub const DANGERBOT: Runner = Runner("namespace-profile-dangerbot");

pub const LINUX_SMALL: Runner = Runner("namespace-profile-zed-small-uncached");
pub const LINUX_MEDIUM: Runner = Runner("namespace-profile-zed-medium-uncached");

// Explicit tags are shared across repositories. Only Zed jobs should use these runners.
pub const ZED_CHECKS_SMALL: Runner =
    Runner("namespace-profile-zed-small-30gb;overrides.cache-tag=zed-linux-checks");
pub const ZED_CHECKS_MEDIUM: Runner =
    Runner("namespace-profile-zed-medium-30gb;overrides.cache-tag=zed-linux-checks");

pub const LINUX_DEFAULT: Runner = LINUX_XL;
pub const LINUX_XL: Runner = Runner("namespace-profile-16x32-ubuntu-2204");
pub const LINUX_LARGE: Runner = Runner("namespace-profile-8x16-ubuntu-2204");

// Using Ubuntu 20.04 for minimal glibc version
pub const LINUX_X86_BUNDLER: Runner = Runner("namespace-profile-32x64-ubuntu-2004");
pub const LINUX_ARM_BUNDLER: Runner = Runner("namespace-profile-8x32-ubuntu-2004-arm-m4");

// Larger Ubuntu runner with glibc 2.39 for extension bundling
pub const LINUX_LARGE_RAM: Runner = Runner("namespace-profile-8x32-ubuntu-2404");

pub const MAC_DEFAULT: Runner = Runner("namespace-profile-mac-large");
pub const MAC_BUNDLER: Runner = Runner("namespace-profile-mac-large-xcode26");
pub const MAC_SMALL: Runner = Runner("namespace-profile-mac-small-50gb");
pub const WINDOWS_DEFAULT: Runner = Runner("self-32vcpu-windows-2022");
// GitHub-hosted. The only runner whose Windows build has the Process Security
// Environment API that the Windows sandbox is built on.
pub const WINDOWS_11_ARM: Runner = Runner("windows-11-arm");

pub struct Runner(&'static str);

impl Into<gh_workflow::RunsOn> for Runner {
    fn into(self) -> gh_workflow::RunsOn {
        self.0.into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Arch {
    X86_64,
    AARCH64,
}

impl std::fmt::Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Arch::X86_64 => write!(f, "x86_64"),
            Arch::AARCH64 => write!(f, "aarch64"),
        }
    }
}

impl Arch {
    pub fn linux_bundler(&self) -> Runner {
        match self {
            Arch::X86_64 => LINUX_X86_BUNDLER,
            Arch::AARCH64 => LINUX_ARM_BUNDLER,
        }
    }

    // Snapcraft can only build a snap for the architecture of its host. These
    // are GitHub-hosted because snapd needs systemd, which the Namespace runner
    // images don't run.
    pub fn linux_snap_builder(&self) -> Runner {
        match self {
            Arch::X86_64 => Runner("ubuntu-24.04"),
            Arch::AARCH64 => Runner("ubuntu-24.04-arm"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Windows,
    Linux,
    Mac,
}

impl Platform {
    pub fn target_triple(self, arch: Arch) -> &'static str {
        match (self, arch) {
            (Self::Linux, Arch::X86_64) => "x86_64-unknown-linux-musl",
            (Self::Linux, Arch::AARCH64) => "aarch64-unknown-linux-musl",
            (Self::Mac, Arch::X86_64) => "x86_64-apple-darwin",
            (Self::Mac, Arch::AARCH64) => "aarch64-apple-darwin",
            (Self::Windows, Arch::X86_64) => "x86_64-pc-windows-msvc",
            (Self::Windows, Arch::AARCH64) => "aarch64-pc-windows-msvc",
        }
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Platform::Windows => write!(f, "windows"),
            Platform::Linux => write!(f, "linux"),
            Platform::Mac => write!(f, "mac"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReleaseChannel {
    Nightly,
}
