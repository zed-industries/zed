//! Standalone JSON-RPC 2.0 stdio binary for the `latex-sync` Zed extension.

use anyhow::Result;
use std::io;
use zed_latex_sync_sidecar::LatexSyncSidecar;

fn main() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut sidecar = LatexSyncSidecar::default();
    sidecar.run_stdio_loop(stdin.lock(), stdout.lock())
}
