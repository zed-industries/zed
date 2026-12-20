//! Standalone `zed-pdf-sidecar` binary speaking newline-delimited JSON-RPC 2.0 over stdio.

use anyhow::Result;
use std::io;
use zed_pdf_sidecar::backend::PopplerBackend;
use zed_pdf_sidecar::{PdfSidecarSession, run_stdio_loop};

fn main() -> Result<()> {
    let backend = PopplerBackend::new();
    let mut session = PdfSidecarSession::new(backend)?;

    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_loop(&mut session, stdin.lock(), stdout.lock())
}
