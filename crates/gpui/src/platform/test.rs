mod dispatcher;
mod display;
mod platform;
#[cfg(any(test, feature = "test-support"))]
mod text_system;
mod window;

pub use dispatcher::*;
pub(crate) use display::*;
pub(crate) use platform::*;
#[cfg(any(test, feature = "test-support"))]
pub use text_system::{RecordedLine, RecordingTextSystem};
pub(crate) use window::*;

#[cfg(any(test, feature = "test-support"))]
pub use platform::{TestScreenCaptureSource, TestScreenCaptureStream};
