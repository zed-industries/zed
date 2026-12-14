use std::{sync::Arc, thread::JoinHandle};

use anyhow::Context;
use cli::{
    CliRequest, CliResponse, IpcHandshake,
    ipc::{IpcOneShotServer, IpcReceiver, IpcSender},
};
use parking_lot::Mutex;
use release_channel::app_identifier;
use util::{ResultExt, paths::parse_path_with_position};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GENERIC_WRITE, GetLastError, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, OPEN_EXISTING,
            PIPE_ACCESS_INBOUND, ReadFile, WriteFile,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeServerProcessId, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_WAIT,
            },
            Threading::CreateMutexW,
        },
        UI::WindowsAndMessaging::AllowSetForegroundWindow,
    },
    core::HSTRING,
};

use crate::{Args, OpenListener, RawOpenRequest};

#[inline]
fn is_first_instance() -> bool {
    unsafe {
        CreateMutexW(
            None,
            false,
            &HSTRING::from(format!("{}-Instance-Mutex", app_identifier())),
        )
        .expect("Unable to create instance mutex.")
    };
    unsafe { GetLastError() != ERROR_ALREADY_EXISTS }
}

pub fn handle_single_instance(opener: OpenListener, args: &Args) -> bool {
    let is_first_instance = is_first_instance();
    if is_first_instance {
        // We are the first instance, listen for messages sent from other instances
        std::thread::Builder::new()
            .name("EnsureSingleton".to_owned())
            .spawn(move || {
                with_pipe(&|url| {
                    opener.open(RawOpenRequest {
                        urls: vec![url],
                        ..Default::default()
                    })
                })
            })
            .unwrap();
    } else if !args.foreground {
        // We are not the first instance, send args to the first instance
        send_args_to_instance(args).log_err();
    }

    is_first_instance
}

fn with_pipe(f: &dyn Fn(String)) {
    let pipe = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(format!("\\\\.\\pipe\\{}-Named-Pipe", app_identifier())),
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
            1,
            128,
            128,
            0,
            None,
        )
    };
    if pipe.is_invalid() {
        log::error!("Failed to create named pipe: {:?}", unsafe {
            GetLastError()
        });
        return;
    }

    loop {
        if let Some(message) = retrieve_message_from_pipe(pipe)
            .context("Failed to read from named pipe")
            .log_err()
        {
            f(message);
        }
    }
}

fn retrieve_message_from_pipe(pipe: HANDLE) -> anyhow::Result<String> {
    unsafe { ConnectNamedPipe(pipe, None)? };
    let message = retrieve_message_from_pipe_inner(pipe);
    unsafe { DisconnectNamedPipe(pipe).log_err() };
    message
}

fn retrieve_message_from_pipe_inner(pipe: HANDLE) -> anyhow::Result<String> {
    let mut buffer = [0u8; 128];
    unsafe {
        ReadFile(pipe, Some(&mut buffer), None, None)?;
    }
    let message = std::ffi::CStr::from_bytes_until_nul(&buffer)?;
    Ok(message.to_string_lossy().into_owned())
}

fn split_paths_and_urls(paths_or_urls: &[String]) -> (Vec<String>, Vec<String>) {
    let mut paths = vec![];
    let mut urls = vec![];
    for path in paths_or_urls {
        if path.starts_with("zed://")
            || path.starts_with("http://")
            || path.starts_with("https://")
            || path.starts_with("file://")
            || path.starts_with("ssh://")
        {
            urls.push(path.clone());
        } else {
            match parse_path_with_position(path) {
                Ok(path) => paths.push(path),
                Err(error) => log::error!("error parsing path argument: {}", error),
            }
        }
    }
    (paths, urls)
}

// This part of code is mostly from crates/cli/src/main.rs
fn send_args_to_instance(args: &Args) -> anyhow::Result<()> {
    if let Some(dock_menu_action_idx) = args.dock_action {
        let url = format!("zed-dock-action://{}", dock_menu_action_idx);
        return write_message_to_instance_pipe(url.as_bytes());
    }

    let (server, server_name) =
        IpcOneShotServer::<IpcHandshake>::new().context("Handshake before Zed spawn")?;
    let url = format!("zed-cli://{server_name}");

    let request = {
        let (paths, urls) = split_paths_and_urls(&args.paths_or_urls);
        let mut diff_paths = vec![];
        for path in args.diff.chunks(2) {
            let old = std::fs::canonicalize(&path[0]).log_err();
            let new = std::fs::canonicalize(&path[1]).log_err();
            if let Some((old, new)) = old.zip(new) {
                diff_paths.push([
                    old.to_string_lossy().into_owned(),
                    new.to_string_lossy().into_owned(),
                ]);
            }
        }

        CliRequest::Open {
            paths,
            urls,
            diff_paths,
            diff_all: false,
            wait: false,
            wsl: args.wsl.clone(),
            open_behavior: Default::default(),
            env: None,
            user_data_dir: args.user_data_dir.clone(),
            dev_container: args.dev_container,
            cwd: std::env::current_dir().ok(),
        }
    };

    let exit_status = Arc::new(Mutex::new(None));
    let sender: JoinHandle<anyhow::Result<()>> = std::thread::Builder::new()
        .name("CliReceiver".to_owned())
        .spawn({
            let exit_status = exit_status.clone();
            move || {
                let (_, handshake) = server.accept().context("Handshake after Zed spawn")?;
                if let Some(status) =
                    forward_cli_request(request, handshake.requests, handshake.responses)?
                {
                    exit_status.lock().replace(status);
                }
                Ok(())
            }
        })
        .unwrap();

    write_message_to_instance_pipe(url.as_bytes())?;
    sender.join().unwrap()?;
    if let Some(exit_status) = exit_status.lock().take() {
        std::process::exit(exit_status);
    }
    Ok(())
}

/// Sends `request` to the running instance and relays its responses.
/// Returns the exit status, if the instance sent one.
fn forward_cli_request(
    request: CliRequest,
    requests: IpcSender<CliRequest>,
    responses: IpcReceiver<CliResponse>,
) -> anyhow::Result<Option<i32>> {
    requests.send(request)?;
    // Zed.exe has no terminal to ask the first-run open behavior question in.
    // Closing the channel leaves it unanswered, so nothing is saved to settings.
    drop(requests);

    while let Ok(response) = responses.recv() {
        match response {
            CliResponse::Ping | CliResponse::PromptOpenBehavior => {}
            CliResponse::Stdout { message } => log::info!("{message}"),
            CliResponse::Stderr { message } => log::error!("{message}"),
            CliResponse::Exit { status } => return Ok(Some(status)),
        }
    }
    Ok(None)
}

fn write_message_to_instance_pipe(message: &[u8]) -> anyhow::Result<()> {
    unsafe {
        let pipe = CreateFileW(
            &HSTRING::from(format!("\\\\.\\pipe\\{}-Named-Pipe", app_identifier())),
            GENERIC_WRITE.0,
            FILE_SHARE_MODE::default(),
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES::default(),
            None,
        )?;
        let mut server_process_id = 0;
        if GetNamedPipeServerProcessId(pipe, &mut server_process_id)
            .log_err()
            .is_some()
        {
            AllowSetForegroundWindow(server_process_id).log_err();
        }
        WriteFile(pipe, Some(message), None, None)?;
        CloseHandle(pipe)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{forward_cli_request, split_paths_and_urls};
    use cli::{CliRequest, CliResponse, ipc};
    use std::path::Path;

    #[test]
    fn test_forward_cli_request_leaves_open_behavior_prompt_unanswered() {
        let (request_tx, request_rx) = ipc::channel::<CliRequest>().unwrap();
        let (response_tx, response_rx) = ipc::channel::<CliResponse>().unwrap();
        let forwarder = std::thread::spawn(move || {
            forward_cli_request(CliRequest::DebugState, request_tx, response_rx)
        });

        assert!(matches!(request_rx.recv(), Ok(CliRequest::DebugState)));
        response_tx.send(CliResponse::PromptOpenBehavior).unwrap();
        // An answer here would be saved to settings as if the user had chosen it.
        assert!(
            request_rx.recv().is_err(),
            "the request channel should close without a SetOpenBehavior answer"
        );

        response_tx.send(CliResponse::Exit { status: 0 }).unwrap();
        assert_eq!(forwarder.join().unwrap().unwrap(), Some(0));
    }

    #[test]
    fn test_split_paths_and_urls() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let canonical = util::paths::canonicalize(Path::new(file)).unwrap();
        let url = "zed://file/C:/project/main.rs:3";

        let (paths, urls) = split_paths_and_urls(&[format!("{file}:2:5"), url.to_string()]);

        assert_eq!(paths, [format!("{}:2:5", canonical.display())]);
        assert_eq!(urls, [url]);
    }
}
