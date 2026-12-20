use anyhow::Result;
use std::io;
use zed_typst_sync_sidecar::TypstSyncSidecar;
use zed_typst_sync_sidecar::compiler::CliTypstBackend;

fn main() -> Result<()> {
    let backend = CliTypstBackend::default();
    let mut sidecar = TypstSyncSidecar::new(backend)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    sidecar.run_stdio_loop(stdin.lock(), stdout.lock())
}
