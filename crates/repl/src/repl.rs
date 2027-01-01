pub mod components;
mod jupyter_settings;
pub mod kernels;
pub mod notebook;
mod outputs;
mod repl_editor;
mod repl_sessions_ui;
mod repl_settings;
mod repl_store;
mod session;

use std::{sync::Arc, time::Duration};

use async_dispatcher::{Dispatcher, Runnable, set_dispatcher};
use gpui::{App, BackgroundExecutor};
pub use jupyter_protocol::ExecutionState;
use project::Fs;

pub use crate::jupyter_settings::JupyterSettings;
pub use crate::kernels::{Kernel, KernelSpecification, KernelStatus, PythonEnvKernelSpecification};
pub use crate::repl_editor::*;
pub use crate::repl_sessions_ui::{
    ClearCurrentOutput, ClearOutputs, Interrupt, ReplSessionsPage, Restart, Run, Sessions, Shutdown,
};
pub use crate::repl_settings::ReplSettings;
pub use crate::repl_store::ReplStore;
pub use crate::session::Session;

pub const KERNEL_DOCS_URL: &str = "https://zed.dev/docs/repl#changing-kernels";

pub fn init(fs: Arc<dyn Fs>, cx: &mut App) {
    set_dispatcher(zed_dispatcher(cx.background_executor().clone()));
    repl_sessions_ui::init(cx);
    ReplStore::init(fs, cx);
}

fn zed_dispatcher(executor: BackgroundExecutor) -> impl Dispatcher {
    struct ZedDispatcher(BackgroundExecutor);

    impl Dispatcher for ZedDispatcher {
        #[track_caller]
        fn dispatch(&self, runnable: Runnable) {
            self.0.spawn(async move { runnable.run() }).detach();
        }

        #[track_caller]
        fn dispatch_after(&self, duration: Duration, runnable: Runnable) {
            let timer = self.0.timer(duration);
            self.0
                .spawn(async move {
                    timer.await;
                    runnable.run()
                })
                .detach();
        }
    }

    ZedDispatcher(executor)
}
