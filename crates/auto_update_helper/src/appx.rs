use std::{mem::DropGuard, path::Path};

use anyhow::{Context as _, Result, bail, ensure};
use url::Url;
use windows::{
    Foundation::Uri,
    Management::Deployment::{AddPackageOptions, PackageManager},
    Win32::{
        Foundation::{ERROR_INSTALL_PACKAGE_NOT_FOUND, ERROR_PACKAGE_NOT_REGISTERED_FOR_USER},
        System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    },
    core::{HRESULT, HSTRING},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Register,
    Unregister,
}

impl Action {
    pub fn parse(argument: &str) -> Option<Self> {
        match argument {
            "--register-explorer-extension" => Some(Self::Register),
            "--unregister-explorer-extension" => Some(Self::Unregister),
            _ => None,
        }
    }

    pub fn run(self, app_dir: &Path) -> Result<()> {
        let name = match option_env!("RELEASE_CHANNEL") {
            Some("stable") => "ZedIndustries.Zed",
            Some("preview") => "ZedIndustries.Zed.Preview",
            Some("nightly") => "ZedIndustries.Zed.Nightly",
            _ => bail!("No Explorer extension for this build"),
        };

        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
        let _winrt = DropGuard::new((), |()| unsafe { RoUninitialize() });
        let manager = PackageManager::new()?;
        log::info!("{self:?} Explorer extension for {name}");
        let deployment = match self {
            Self::Register => {
                let (directory, package) = package_urls(app_dir)?;
                let directory = Uri::CreateUri(&HSTRING::from(directory.as_str()))?;
                let package = Uri::CreateUri(&HSTRING::from(package.as_str()))?;
                let options = AddPackageOptions::new()?;
                options.SetExternalLocationUri(&directory)?;
                manager.AddPackageByUriAsync(&package, &options)
            }
            Self::Unregister => {
                // Older installers also remove this exact package, independent of Zed's version.
                let full_name = format!("{name}_1.0.0.0_neutral__japxn1gcva8rg");
                manager.RemovePackageAsync(&HSTRING::from(full_name))
            }
        };

        // Setup must finish unregistering before replacing the external DLL.
        let result = match deployment.and_then(|operation| operation.join()) {
            Ok(result) => result,
            Err(error) if self.already_absent(error.code()) => return Ok(()),
            Err(error) => return Err(error).context("Explorer extension deployment failed"),
        };
        let code = result.ExtendedErrorCode()?;
        ensure!(
            code.is_ok() || self.already_absent(code),
            "Deployment failed ({code:?}, activity {:?}): {}",
            result.ActivityId()?,
            result.ErrorText()?
        );
        Ok(())
    }

    fn already_absent(self, code: HRESULT) -> bool {
        self == Self::Unregister
            && (code == HRESULT::from_win32(ERROR_INSTALL_PACKAGE_NOT_FOUND.0)
                || code == HRESULT::from_win32(ERROR_PACKAGE_NOT_REGISTERED_FOR_USER.0))
    }
}

fn package_urls(app_dir: &Path) -> Result<(Url, Url)> {
    let directory = Url::from_directory_path(app_dir)
        .map_err(|()| anyhow::anyhow!("Invalid install path: {}", app_dir.display()))?;
    let package = directory.join("appx/Zed.appx")?;
    Ok((directory, package))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_paths_are_relative_to_the_install_root() -> Result<()> {
        let (directory, package) = package_urls(Path::new(r"C:\Zed Nightly #1"))?;
        assert_eq!(directory.as_str(), "file:///C:/Zed%20Nightly%20%231/");
        assert_eq!(
            package.as_str(),
            "file:///C:/Zed%20Nightly%20%231/appx/Zed.appx"
        );
        Ok(())
    }

    #[test]
    fn installer_commands_are_not_update_arguments() {
        let installer = include_str!("../../zed/resources/windows/zed.iss");
        for (argument, action) in [
            ("--register-explorer-extension", Action::Register),
            ("--unregister-explorer-extension", Action::Unregister),
        ] {
            assert!(installer.contains(argument));
            assert_eq!(Action::parse(argument), Some(action));
        }
        assert_eq!(Action::parse("--launch"), None);
        assert_eq!(Action::parse("--user-data-dir"), None);
    }

    #[test]
    fn absent_package_is_only_successful_for_removal() {
        for error in [
            ERROR_INSTALL_PACKAGE_NOT_FOUND,
            ERROR_PACKAGE_NOT_REGISTERED_FOR_USER,
        ] {
            let code = HRESULT::from_win32(error.0);
            assert!(Action::Unregister.already_absent(code));
            assert!(!Action::Register.already_absent(code));
        }
        let denied = windows::Win32::Foundation::E_ACCESSDENIED;
        assert!(!Action::Unregister.already_absent(denied));
    }
}
