//! Asks for a file. GPUI cannot say in which folder the dialog starts, and macOS
//! starts it in the folder that was used last, which can be any project's.

use std::path::{Path, PathBuf};

use anyhow::Result;
use futures::channel::oneshot;
use gpui::App;

#[cfg(all(target_os = "macos", not(any(test, feature = "test-support"))))]
pub fn choose_file(
    folder: Option<&Path>,
    accept: &str,
    cx: &App,
) -> oneshot::Receiver<Result<Option<PathBuf>>> {
    use std::cell::Cell;

    use anyhow::Context as _;
    use block2::RcBlock;
    use objc2::{ClassType as _, msg_send, rc::Retained};
    use objc2_app_kit::{NSModalResponse, NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::{NSString, NSURL};

    let (sender, receiver) = oneshot::channel();
    let folder = folder.map(Path::to_owned);
    let accept = accept.to_owned();
    // Outside of the update that asks, because the dialog runs the event loop.
    cx.foreground_executor()
        .spawn(async move {
            // SAFETY: The foreground executor runs on the main thread. As in GPUI,
            // the message is sent by hand because AppKit can return nil here.
            let dialog: Option<Retained<NSOpenPanel>> =
                unsafe { msg_send![NSOpenPanel::class(), openPanel] };
            let Some(dialog) = dialog else {
                let failed = Err(anyhow::anyhow!("macOS could not open the file dialog"));
                if sender.send(failed).is_err() {
                    log::debug!("nobody waits for the file any more");
                }
                return;
            };
            dialog.setCanChooseFiles(true);
            dialog.setCanChooseDirectories(false);
            dialog.setAllowsMultipleSelection(false);
            dialog.setPrompt(Some(&NSString::from_str(&accept)));
            if let Some(folder) = folder.and_then(NSURL::from_directory_path) {
                dialog.setDirectoryURL(Some(&folder));
            }
            let sender = Cell::new(Some(sender));
            let answered = RcBlock::new({
                let dialog = dialog.clone();
                move |response: NSModalResponse| {
                    let Some(sender) = sender.take() else {
                        return;
                    };
                    let chosen = if response == NSModalResponseOK {
                        let url = dialog.URLs().firstObject();
                        let path = url.and_then(|url| url.to_file_path());
                        path.context("the chosen file has no path").map(Some)
                    } else {
                        Ok(None)
                    };
                    if sender.send(chosen).is_err() {
                        log::debug!("nobody waits for the file any more");
                    }
                }
            });
            dialog.beginWithCompletionHandler(&answered);
        })
        .detach();
    receiver
}

#[cfg(not(all(target_os = "macos", not(any(test, feature = "test-support")))))]
pub fn choose_file(
    _folder: Option<&Path>,
    accept: &str,
    cx: &App,
) -> oneshot::Receiver<Result<Option<PathBuf>>> {
    let (sender, receiver) = oneshot::channel();
    let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(accept.to_owned().into()),
    });
    cx.foreground_executor()
        .spawn(async move {
            let chosen = match chosen.await {
                Ok(chosen) => chosen.map(|paths| paths.and_then(|paths| paths.into_iter().next())),
                Err(error) => Err(error.into()),
            };
            if sender.send(chosen).is_err() {
                log::debug!("nobody waits for the file any more");
            }
        })
        .detach();
    receiver
}
