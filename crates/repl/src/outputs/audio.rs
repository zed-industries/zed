//! Native audio playback for Jupyter outputs (`IPython.display.Audio` and
//! direct `audio/*` mime types).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use audio::{AudioSettings, ClipPlayback, probe_duration};
use base64::Engine as _;
use gpui::{
    App, Bounds, ClipboardItem, Context, EntityId, Global, MouseButton, Pixels, Point, Render,
    Task, WeakEntity, Window, canvas, prelude::*,
};
use html_to_markdown::{
    HandleTag, HtmlElement, MarkdownWriter, StartTagOutcome, TagHandler, convert_html_to_markdown,
};
use settings::Settings as _;
use ui::{CommonAnimationExt, IconButton, LabelSize, ProgressBar, Tooltip, prelude::*};
use util::ResultExt;

use crate::outputs::OutputContent;

const MAX_DECODED_AUDIO_BYTES: usize = 64 * 1024 * 1024;
const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) fn is_audio_mime(mime: &str) -> bool {
    mime.starts_with("audio/")
}

pub(crate) fn decode_audio_base64(encoded: &str) -> anyhow::Result<Arc<[u8]>> {
    let filtered = encoded.replace(&[' ', '\n', '\t', '\r', '\x0b', '\x0c'][..], "");
    let bytes = base64::engine::general_purpose::STANDARD.decode(filtered)?;
    anyhow::ensure!(
        bytes.len() <= MAX_DECODED_AUDIO_BYTES,
        "audio data exceeds the {} byte limit",
        MAX_DECODED_AUDIO_BYTES
    );
    Ok(bytes.into())
}

pub(crate) enum HtmlAudio {
    Decoded(Arc<[u8]>),
    Unplayable(String),
    NotAudio,
}

/// Extracts embedded audio from an HTML output produced by e.g. `IPython.display.Audio`.
pub(crate) fn extract_audio_from_html(html: &str) -> HtmlAudio {
    let extractor = Rc::new(RefCell::new(AudioExtractor::default()));
    let mut handlers: Vec<TagHandler> = vec![extractor.clone()];
    if convert_html_to_markdown(html.as_bytes(), &mut handlers).is_err() {
        return HtmlAudio::NotAudio;
    }
    let extractor = extractor.borrow();
    if !extractor.found {
        return HtmlAudio::NotAudio;
    }
    match extractor.src.as_deref() {
        None => HtmlAudio::Unplayable("Audio element has no source".to_string()),
        Some(src) => match decode_data_uri(src) {
            Ok(data) => HtmlAudio::Decoded(data),
            Err(reason) => HtmlAudio::Unplayable(reason),
        },
    }
}

fn decode_data_uri(src: &str) -> Result<Arc<[u8]>, String> {
    let Some(rest) = src.strip_prefix("data:") else {
        return Err("Remote audio URLs are not supported".to_string());
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err("Malformed audio data URI".to_string());
    };
    let mime = meta.split(';').next().unwrap_or("");
    if !is_audio_mime(mime) {
        return Err(format!("Unsupported media type in audio element: {mime}"));
    }
    if !meta
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"))
    {
        return Err("Only base64-encoded audio is supported".to_string());
    }
    decode_audio_base64(payload).map_err(|error| format!("Failed to decode audio: {error}"))
}

#[derive(Default)]
struct AudioExtractor {
    found: bool,
    src: Option<String>,
}

impl HandleTag for AudioExtractor {
    fn should_handle(&self, tag: &str) -> bool {
        tag == "audio" || tag == "source"
    }

    fn handle_tag_start(
        &mut self,
        tag: &HtmlElement,
        writer: &mut MarkdownWriter,
    ) -> StartTagOutcome {
        if tag.tag() == "audio" {
            self.found = true;
            if self.src.is_none() {
                self.src = tag.attr("src");
            }
            return StartTagOutcome::Continue;
        }
        if writer.is_inside("audio") && self.src.is_none() {
            self.src = tag.attr("src");
        }
        StartTagOutcome::Skip
    }
}

enum AudioState {
    Loading,
    Ready,
    Playing,
    Paused,
    Finished,
    Unsupported(String),
    Error(String),
}

trait Playback {
    fn pause(&self);
    fn resume(&self);
    fn position(&self) -> Duration;
    fn duration(&self) -> Option<Duration>;
    fn is_finished(&self) -> bool;
    fn seek(&self, position: Duration);
}

impl Playback for ClipPlayback {
    fn pause(&self) {
        ClipPlayback::pause(self);
    }

    fn resume(&self) {
        ClipPlayback::resume(self);
    }

    fn position(&self) -> Duration {
        ClipPlayback::position(self)
    }

    fn duration(&self) -> Option<Duration> {
        ClipPlayback::duration(self)
    }

    fn is_finished(&self) -> bool {
        ClipPlayback::is_finished(self)
    }

    fn seek(&self, position: Duration) {
        ClipPlayback::seek(self, position).log_err();
    }
}

/// At most one audio output plays at a time; starting a new one supersedes the previous.
#[derive(Default)]
struct ActiveAudioPlayback(Option<WeakEntity<AudioView>>);

impl Global for ActiveAudioPlayback {}

pub struct AudioView {
    data: Arc<[u8]>,
    duration: Option<Duration>,
    position: Duration,
    playback: Option<Box<dyn Playback>>,
    state: AudioState,
    task: Option<Task<()>>,
    progress_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    dragging: bool,
}

impl AudioView {
    pub fn new(data: Arc<[u8]>, cx: &mut Context<Self>) -> Self {
        let probe_data = data.clone();
        let mut view = Self {
            data,
            duration: None,
            position: Duration::ZERO,
            playback: None,
            state: AudioState::Loading,
            task: None,
            progress_bounds: Rc::new(Cell::new(None)),
            dragging: false,
        };
        view.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { probe_duration(probe_data) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(duration) => {
                        this.duration = duration;
                        if matches!(this.state, AudioState::Loading) {
                            this.state = AudioState::Ready;
                        }
                    }
                    Err(error) => {
                        if matches!(this.state, AudioState::Loading) {
                            this.state = AudioState::Error(error.to_string());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        view
    }

    pub fn unsupported(reason: &str) -> Self {
        Self {
            data: Arc::new([]),
            duration: None,
            position: Duration::ZERO,
            playback: None,
            state: AudioState::Unsupported(reason.to_string()),
            task: None,
            progress_bounds: Rc::new(Cell::new(None)),
            dragging: false,
        }
    }

    fn claim_active(&mut self, cx: &mut Context<Self>) {
        let this_id = cx.entity_id();
        cx.default_global::<ActiveAudioPlayback>();
        let previous = cx.global_mut::<ActiveAudioPlayback>().0.take();
        if let Some(previous) = previous
            && previous.entity_id() != this_id
        {
            previous.update(cx, |view, cx| view.stop_playback(cx)).ok();
        }
        cx.global_mut::<ActiveAudioPlayback>().0 = Some(cx.entity().downgrade());
    }

    fn clear_active(this_id: EntityId, cx: &mut App) {
        cx.default_global::<ActiveAudioPlayback>();
        if cx
            .global::<ActiveAudioPlayback>()
            .0
            .as_ref()
            .is_some_and(|active| active.entity_id() == this_id)
        {
            cx.global_mut::<ActiveAudioPlayback>().0 = None;
        }
    }

    fn start_position(&self) -> Duration {
        match self.duration {
            Some(duration) if self.position < duration => self.position,
            _ => Duration::ZERO,
        }
    }

    fn begin_playback(&mut self, cx: &mut Context<Self>) {
        self.claim_active(cx);
        let data = self.data.clone();
        let device = AudioSettings::get_global(cx).output_audio_device.clone();
        let start_position = self.start_position();
        self.position = start_position;
        self.state = AudioState::Loading;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { ClipPlayback::start(data, device, start_position) })
                .await
                .map(|playback| Box::new(playback) as Box<dyn Playback>);
            this.update(cx, |this, cx| this.on_playback_started(result, cx))
                .ok();
        }));
        cx.notify();
    }

    fn on_playback_started(
        &mut self,
        result: Result<Box<dyn Playback>, anyhow::Error>,
        cx: &mut Context<Self>,
    ) {
        let this_id = cx.entity_id();
        cx.default_global::<ActiveAudioPlayback>();
        let still_active = cx
            .global::<ActiveAudioPlayback>()
            .0
            .as_ref()
            .is_some_and(|active| active.entity_id() == this_id);
        if !still_active {
            // Superseded while starting; dropping the result stops the playback.
            drop(result);
            if matches!(self.state, AudioState::Loading) {
                self.state = AudioState::Ready;
            }
            cx.notify();
            return;
        }
        match result {
            Ok(playback) => {
                self.duration = self.duration.or_else(|| playback.duration());
                self.playback = Some(playback);
                self.state = AudioState::Playing;
                self.spawn_progress(cx);
                cx.notify();
            }
            Err(error) => {
                self.playback = None;
                self.state = AudioState::Error(error.to_string());
                Self::clear_active(this_id, cx);
                cx.notify();
            }
        }
    }

    fn spawn_progress(&mut self, cx: &mut Context<Self>) {
        self.task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_POLL_INTERVAL).await;
                let finished = this
                    .update(cx, |this, cx| {
                        let Some(playback) = this.playback.as_ref() else {
                            return true;
                        };
                        let finished = playback.is_finished();
                        this.position = if finished {
                            this.duration.unwrap_or_else(|| playback.position())
                        } else {
                            playback.position()
                        };
                        if finished {
                            this.state = AudioState::Finished;
                            Self::clear_active(cx.entity_id(), cx);
                        }
                        cx.notify();
                        finished
                    })
                    .unwrap_or(true);
                if finished {
                    break;
                }
            }
        }));
    }

    fn stop_playback(&mut self, cx: &mut Context<Self>) {
        // Dropping the playback stops the sound and closes its stream.
        self.playback = None;
        self.task = None;
        self.position = Duration::ZERO;
        if matches!(self.state, AudioState::Playing | AudioState::Paused) {
            self.state = AudioState::Ready;
        }
        Self::clear_active(cx.entity_id(), cx);
        cx.notify();
    }

    fn seek_to(&mut self, target: Duration, cx: &mut Context<Self>) {
        let target = self
            .duration
            .map_or(target, |duration| target.min(duration));
        if matches!(self.state, AudioState::Playing | AudioState::Paused)
            && let Some(playback) = self.playback.as_ref()
        {
            playback.seek(target);
        }
        self.position = target;
        cx.notify();
    }

    fn seek_from_pointer(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(bounds) = self.progress_bounds.get() else {
            return;
        };
        let Some(duration) = self.duration else {
            return;
        };
        let ratio = ((pointer.x - bounds.origin.x) / bounds.size.width).clamp(0., 1.);
        let target = Duration::from_secs_f64(f64::from(ratio) * duration.as_secs_f64());
        self.seek_to(target, cx);
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        match self.state {
            AudioState::Ready | AudioState::Finished => self.begin_playback(cx),
            AudioState::Playing => {
                if let Some(playback) = self.playback.as_ref() {
                    playback.pause();
                }
                self.task = None;
                self.state = AudioState::Paused;
                cx.notify();
            }
            AudioState::Paused => {
                if let Some(playback) = self.playback.as_ref() {
                    playback.resume();
                }
                self.state = AudioState::Playing;
                self.spawn_progress(cx);
                cx.notify();
            }
            AudioState::Loading | AudioState::Unsupported(_) | AudioState::Error(_) => {}
        }
    }

    fn render_progress(&self, this_id: EntityId, cx: &mut Context<Self>) -> impl IntoElement {
        match self.duration {
            Some(duration) => {
                let bounds_cell = self.progress_bounds.clone();
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(("audio-progress-track", this_id))
                            .relative()
                            .w(px(240.))
                            .cursor_pointer()
                            .child(
                                ProgressBar::new(
                                    ("audio-progress", this_id),
                                    self.position.as_secs_f32(),
                                    duration.as_secs_f32(),
                                    cx,
                                )
                                .fg_color(cx.theme().colors().icon_accent)
                                .bg_color(cx.theme().colors().border),
                            )
                            .child(
                                canvas(
                                    move |bounds, _window, _cx| {
                                        bounds_cell.set(Some(bounds));
                                    },
                                    |_bounds, _state, _window, _cx| {},
                                )
                                .size_full()
                                .absolute()
                                .top_0()
                                .left_0(),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                                    this.dragging = true;
                                    this.seek_from_pointer(event.position, cx);
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                |this, event: &gpui::MouseMoveEvent, _, cx| {
                                    if this.dragging {
                                        this.seek_from_pointer(event.position, cx);
                                    }
                                },
                            ))
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _cx| {
                                    this.dragging = false;
                                }),
                            )
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _cx| {
                                    this.dragging = false;
                                }),
                            ),
                    )
                    .child(
                        Label::new(format!(
                            "{} / {}",
                            format_time(self.position),
                            format_time(duration)
                        ))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
            None => Label::new(format_time(self.position))
                .color(Color::Muted)
                .size(LabelSize::Small)
                .into_any_element(),
        }
    }
}

fn format_time(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    format!("{}:{:02}", total_seconds / 60, total_seconds % 60)
}

impl Render for AudioView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this_id = cx.entity_id();
        match &self.state {
            AudioState::Loading => h_flex()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(IconName::ArrowCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(3),
                )
                .child(Label::new("Loading audio...").color(Color::Muted))
                .into_any_element(),
            AudioState::Unsupported(reason) => h_flex()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
                .child(Label::new(reason.clone()).color(Color::Muted))
                .into_any_element(),
            AudioState::Error(reason) => h_flex()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Error),
                )
                .child(Label::new(reason.clone()).color(Color::Error))
                .into_any_element(),
            state => {
                let playing = matches!(state, AudioState::Playing);
                let has_playback = matches!(state, AudioState::Playing | AudioState::Paused);
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        IconButton::new(
                            ("audio-toggle", this_id),
                            if playing {
                                IconName::DebugPause
                            } else {
                                IconName::PlayFilled
                            },
                        )
                        .icon_size(IconSize::Small)
                        .style(ButtonStyle::Transparent)
                        .tooltip(Tooltip::text(if playing { "Pause" } else { "Play" }))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle(cx))),
                    )
                    .when(has_playback, |this| {
                        this.child(
                            IconButton::new(("audio-stop", this_id), IconName::Stop)
                                .icon_size(IconSize::Small)
                                .style(ButtonStyle::Transparent)
                                .tooltip(Tooltip::text("Stop"))
                                .on_click(cx.listener(|this, _, _, cx| this.stop_playback(cx))),
                        )
                    })
                    .child(self.render_progress(this_id, cx))
                    .into_any_element()
            }
        }
    }
}

impl OutputContent for AudioView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct MockPlayback {
        position_ms: AtomicU64,
        duration: Option<Duration>,
        finished: AtomicBool,
    }

    impl MockPlayback {
        fn new(duration: Option<Duration>) -> Self {
            Self {
                position_ms: AtomicU64::new(0),
                duration,
                finished: AtomicBool::new(false),
            }
        }

        fn set_finished(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    impl Playback for MockPlayback {
        fn pause(&self) {}

        fn resume(&self) {}

        fn position(&self) -> Duration {
            Duration::from_millis(self.position_ms.load(Ordering::SeqCst))
        }

        fn duration(&self) -> Option<Duration> {
            self.duration
        }

        fn is_finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }

        fn seek(&self, position: Duration) {
            self.position_ms
                .store(position.as_millis() as u64, Ordering::SeqCst);
        }
    }

    /// A minimal 0.1s 16-bit PCM mono WAV at 8kHz.
    fn test_wav() -> Vec<u8> {
        let sample_rate = 8000u32;
        let sample_count = sample_rate / 10;
        let data_len = sample_count * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for index in 0..sample_count {
            let sample = ((index % 100) as i16) * 300;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }

    fn data_uri_html(payload: &str) -> String {
        format!(
            r#"<audio controls="controls"><source src="data:audio/wav;base64,{payload}" type="audio/wav"/></audio>"#
        )
    }

    #[test]
    fn test_extract_audio_from_source_data_uri() {
        let payload = base64::engine::general_purpose::STANDARD.encode(test_wav());
        match extract_audio_from_html(&data_uri_html(&payload)) {
            HtmlAudio::Decoded(data) => assert_eq!(data.as_ref(), test_wav().as_slice()),
            other => panic!("expected Decoded, got {}", discriminant_name(&other)),
        }
    }

    #[test]
    fn test_extract_audio_from_audio_src_attribute() {
        let payload = base64::engine::general_purpose::STANDARD.encode(test_wav());
        let html = format!(r#"<audio controls src="data:audio/wav;base64,{payload}"></audio>"#);
        assert!(matches!(
            extract_audio_from_html(&html),
            HtmlAudio::Decoded(_)
        ));
    }

    #[test]
    fn test_extract_audio_without_audio_tag() {
        assert!(matches!(
            extract_audio_from_html("<h1>Hello</h1>"),
            HtmlAudio::NotAudio
        ));
    }

    #[test]
    fn test_extract_audio_remote_url() {
        let html =
            r#"<audio controls><source src="https://example.com/a.wav" type="audio/wav"/></audio>"#;
        match extract_audio_from_html(html) {
            HtmlAudio::Unplayable(reason) => assert!(reason.contains("Remote audio")),
            other => panic!("expected Unplayable, got {}", discriminant_name(&other)),
        }
    }

    #[test]
    fn test_extract_audio_missing_source() {
        assert!(matches!(
            extract_audio_from_html(r#"<audio controls="controls"></audio>"#),
            HtmlAudio::Unplayable(_)
        ));
    }

    #[test]
    fn test_extract_audio_invalid_base64() {
        let html = data_uri_html("!!!not-base64!!!");
        match extract_audio_from_html(&html) {
            HtmlAudio::Unplayable(reason) => assert!(reason.contains("decode")),
            other => panic!("expected Unplayable, got {}", discriminant_name(&other)),
        }
    }

    #[test]
    fn test_extract_audio_non_audio_data_uri() {
        let payload = base64::engine::general_purpose::STANDARD.encode(b"plain text");
        let html =
            format!(r#"<audio controls><source src="data:text/plain;base64,{payload}"/></audio>"#);
        match extract_audio_from_html(&html) {
            HtmlAudio::Unplayable(reason) => assert!(reason.contains("Unsupported media type")),
            other => panic!("expected Unplayable, got {}", discriminant_name(&other)),
        }
    }

    #[test]
    fn test_extract_audio_uses_first_source() {
        let first = base64::engine::general_purpose::STANDARD.encode(b"first-audio");
        let second = base64::engine::general_purpose::STANDARD.encode(b"second-audio");
        let html = format!(
            r#"<audio controls><source src="data:audio/wav;base64,{first}"/><source src="data:audio/wav;base64,{second}"/></audio>"#
        );
        match extract_audio_from_html(&html) {
            HtmlAudio::Decoded(data) => assert_eq!(data.as_ref(), b"first-audio"),
            other => panic!("expected Decoded, got {}", discriminant_name(&other)),
        }
    }

    #[test]
    fn test_extract_audio_malformed_html() {
        assert!(matches!(
            extract_audio_from_html("<<<>>> not html"),
            HtmlAudio::NotAudio
        ));
    }

    #[test]
    fn test_extract_audio_source_outside_audio_is_ignored() {
        let payload = base64::engine::general_purpose::STANDARD.encode(b"image-data");
        let html =
            format!(r#"<picture><source srcset="data:image/png;base64,{payload}"/></picture>"#);
        assert!(matches!(
            extract_audio_from_html(&html),
            HtmlAudio::NotAudio
        ));
    }

    fn discriminant_name(html_audio: &HtmlAudio) -> &'static str {
        match html_audio {
            HtmlAudio::Decoded(_) => "Decoded",
            HtmlAudio::Unplayable(_) => "Unplayable",
            HtmlAudio::NotAudio => "NotAudio",
        }
    }

    #[gpui::test]
    fn test_probe_valid_wav_reaches_ready(cx: &mut TestAppContext) {
        let wav = test_wav();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(wav.into(), cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            let view = view.read(cx);
            assert!(
                matches!(view.state, AudioState::Ready),
                "valid wav should reach Ready"
            );
            assert!(view.duration.is_some());
        });
    }

    #[gpui::test]
    fn test_probe_invalid_data_reaches_error(cx: &mut TestAppContext) {
        let garbage: Vec<u8> = b"not audio at all".to_vec();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(garbage.into(), cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            let view = view.read(cx);
            assert!(
                matches!(view.state, AudioState::Error(_)),
                "garbage data should reach Error"
            );
        });
    }

    #[gpui::test]
    fn test_playback_state_transitions(cx: &mut TestAppContext) {
        let wav = test_wav();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            view.update(cx, |this, cx| {
                this.claim_active(cx);
                let mock = MockPlayback::new(Some(Duration::from_millis(100)));
                this.on_playback_started(Ok(Box::new(mock)), cx);
                assert!(
                    matches!(this.state, AudioState::Playing),
                    "start should transition to Playing"
                );

                this.toggle(cx);
                assert!(
                    matches!(this.state, AudioState::Paused),
                    "toggle while Playing should pause"
                );

                this.toggle(cx);
                assert!(
                    matches!(this.state, AudioState::Playing),
                    "toggle while Paused should resume"
                );

                this.stop_playback(cx);
                assert!(
                    matches!(this.state, AudioState::Ready),
                    "stop should return to Ready"
                );
                assert_eq!(this.position, Duration::ZERO);
                assert!(this.playback.is_none());
            });
        });
    }

    #[gpui::test]
    fn test_playback_finish_detection(cx: &mut TestAppContext) {
        let wav = test_wav();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            view.update(cx, |this, cx| {
                this.claim_active(cx);
                let mock = MockPlayback::new(Some(Duration::from_millis(50)));
                mock.set_finished();
                this.on_playback_started(Ok(Box::new(mock)), cx);
                assert!(matches!(this.state, AudioState::Playing));
            });
        });

        cx.background_executor
            .advance_clock(PROGRESS_POLL_INTERVAL + Duration::from_millis(50));
        cx.run_until_parked();

        cx.update(|cx| {
            assert!(
                matches!(view.read(cx).state, AudioState::Finished),
                "finished playback should reach Finished"
            );
            assert_eq!(
                view.read(cx).position,
                Duration::from_millis(100),
                "finishing should snap progress to the full clip duration"
            );
            assert!(
                cx.global::<ActiveAudioPlayback>().0.is_none(),
                "finishing should clear the active playback"
            );
        });
    }

    #[gpui::test]
    fn test_seek_updates_position(cx: &mut TestAppContext) {
        let wav = test_wav();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            view.update(cx, |this, cx| {
                this.seek_to(Duration::from_millis(50), cx);
                assert_eq!(
                    this.position,
                    Duration::from_millis(50),
                    "seek while idle should record the target position"
                );
                assert!(this.playback.is_none());

                this.claim_active(cx);
                let mock = MockPlayback::new(Some(Duration::from_millis(100)));
                this.on_playback_started(Ok(Box::new(mock)), cx);

                this.seek_to(Duration::from_millis(30), cx);
                assert_eq!(this.position, Duration::from_millis(30));
                let playback = this.playback.as_ref().expect("playback should exist");
                assert_eq!(
                    playback.position(),
                    Duration::from_millis(30),
                    "seek while playing should move the playback"
                );

                this.seek_to(Duration::from_millis(500), cx);
                assert_eq!(
                    this.position,
                    Duration::from_millis(100),
                    "seek should clamp to the clip duration"
                );
            });
        });
    }

    #[gpui::test]
    fn test_start_position_after_finish_and_seek(cx: &mut TestAppContext) {
        let wav = test_wav();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            view.update(cx, |this, cx| {
                this.claim_active(cx);
                let mock = MockPlayback::new(Some(Duration::from_millis(100)));
                mock.set_finished();
                this.on_playback_started(Ok(Box::new(mock)), cx);

                this.position = Duration::from_millis(100);
                assert_eq!(
                    this.start_position(),
                    Duration::ZERO,
                    "replaying a finished clip should restart from the beginning"
                );

                this.position = Duration::from_millis(40);
                assert_eq!(
                    this.start_position(),
                    Duration::from_millis(40),
                    "playing after a seek should start from the seek position"
                );
            });
        });
    }

    #[gpui::test]
    fn test_playback_start_error(cx: &mut TestAppContext) {
        let wav = test_wav();
        let view = cx.update(|cx| cx.new(|cx| AudioView::new(wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            view.update(cx, |this, cx| {
                this.claim_active(cx);
                this.on_playback_started(Err(anyhow::anyhow!("no output device")), cx);
                assert!(
                    matches!(this.state, AudioState::Error(_)),
                    "failed start should surface an error"
                );
                assert!(
                    cx.global::<ActiveAudioPlayback>().0.is_none(),
                    "failed start should clear the active playback"
                );
            });
        });
    }

    #[gpui::test]
    fn test_claim_active_stops_previous(cx: &mut TestAppContext) {
        let first_wav = test_wav();
        let second_wav = test_wav();
        let first = cx.update(|cx| cx.new(|cx| AudioView::new(first_wav.into(), cx)));
        let second = cx.update(|cx| cx.new(|cx| AudioView::new(second_wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            first.update(cx, |this, cx| {
                this.claim_active(cx);
                let mock = MockPlayback::new(Some(Duration::from_millis(100)));
                this.on_playback_started(Ok(Box::new(mock)), cx);
                assert!(matches!(this.state, AudioState::Playing));
            });

            second.update(cx, |this, cx| this.claim_active(cx));

            let first_state = first.read(cx);
            assert!(
                matches!(first_state.state, AudioState::Ready),
                "previous playback should stop when another output claims playback"
            );
            assert!(first_state.playback.is_none());
            assert!(
                matches!(second.read(cx).state, AudioState::Ready),
                "claimer stays Ready until it starts"
            );
        });
    }

    #[gpui::test]
    fn test_superseded_start_does_not_play(cx: &mut TestAppContext) {
        let first_wav = test_wav();
        let second_wav = test_wav();
        let first = cx.update(|cx| cx.new(|cx| AudioView::new(first_wav.into(), cx)));
        let second = cx.update(|cx| cx.new(|cx| AudioView::new(second_wav.into(), cx)));
        cx.run_until_parked();

        cx.update(|cx| {
            first.update(cx, |this, cx| this.claim_active(cx));
            second.update(cx, |this, cx| this.claim_active(cx));

            // First output's start finishes after it was superseded.
            first.update(cx, |this, cx| {
                let mock = MockPlayback::new(Some(Duration::from_millis(100)));
                this.on_playback_started(Ok(Box::new(mock)), cx);
                assert!(
                    this.playback.is_none(),
                    "superseded start must not store playback"
                );
                assert!(
                    matches!(this.state, AudioState::Ready),
                    "superseded start should fall back to Ready"
                );
            });
        });
    }
}
