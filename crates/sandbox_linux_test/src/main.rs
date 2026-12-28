//! Supervisor and helper entry points for the sandbox behaviour tests.
//!
//! The integration test's main belongs to libtest, so the supervisor and
//! helper need a separate executable to handle their private arguments.

fn main() {
    #[cfg(target_os = "linux")]
    sandbox_linux::run_hidden_entrypoint_if_invoked();
    panic!("only the sandbox test harness should invoke this binary");
}
