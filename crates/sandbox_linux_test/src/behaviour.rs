//! Run the Linux sandbox reference examples in one NixOS VM.

#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "VM tests synchronously drive sandboxed commands"
)]

mod definitions;
mod goals;
mod harness;
mod host;
mod permissions_and_capabilities;
mod policy_interpretation;
mod security_invariants;

use std::fs::{self, File, read, write};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use harness::{Access::*, SandboxTestContext, fs, in_sandbox};
use sandbox_linux::Permission;

#[track_caller]
fn assert_denied<T: std::fmt::Debug>(result: std::io::Result<T>) {
    let error = result.unwrap_err();
    assert!(
        matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        ),
        "{error}"
    );
}
