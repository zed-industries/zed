use crate::{ScreenCaptureFrame, ScreenCaptureSource, ScreenCaptureStream, SourceMetadata};
use anyhow::Result;
use futures::channel::oneshot;
use gpui::{App, DevicePixels, ForegroundExecutor, Global, size};
use std::rc::Rc;

/// A fake screen capture source, for tests.
#[derive(Clone, Default)]
pub struct TestScreenCaptureSource;

/// A fake screen capture stream, for tests.
pub struct TestScreenCaptureStream;

impl TestScreenCaptureSource {
    pub fn new() -> Self {
        Self
    }
}

impl ScreenCaptureSource for TestScreenCaptureSource {
    fn metadata(&self) -> Result<SourceMetadata> {
        Ok(test_metadata())
    }

    fn stream(
        &self,
        _foreground_executor: &ForegroundExecutor,
        _frame_callback: Box<dyn Fn(ScreenCaptureFrame) + Send>,
    ) -> oneshot::Receiver<Result<Box<dyn ScreenCaptureStream>>> {
        let (tx, rx) = oneshot::channel();
        tx.send(Ok(
            Box::new(TestScreenCaptureStream) as Box<dyn ScreenCaptureStream>
        ))
        .ok();
        rx
    }
}

impl ScreenCaptureStream for TestScreenCaptureStream {
    fn metadata(&self) -> Result<SourceMetadata> {
        Ok(test_metadata())
    }
}

fn test_metadata() -> SourceMetadata {
    SourceMetadata {
        id: 0,
        is_main: None,
        label: None,
        resolution: size(DevicePixels(1), DevicePixels(1)),
    }
}

#[derive(Default)]
struct TestSources(Vec<TestScreenCaptureSource>);

impl Global for TestSources {}

/// Sets the screens [`crate::sources`] returns in tests.
pub fn set_test_sources(cx: &mut App, sources: Vec<TestScreenCaptureSource>) {
    cx.set_global(TestSources(sources));
}

pub(crate) fn sources(cx: &App) -> oneshot::Receiver<Result<Vec<Rc<dyn ScreenCaptureSource>>>> {
    let sources = cx
        .try_global::<TestSources>()
        .map(|sources| {
            sources
                .0
                .iter()
                .map(|source| Rc::new(source.clone()) as Rc<dyn ScreenCaptureSource>)
                .collect()
        })
        .unwrap_or_default();
    let (tx, rx) = oneshot::channel();
    tx.send(Ok(sources)).ok();
    rx
}
