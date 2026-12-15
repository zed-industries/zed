#[cfg(target_os = "windows")]
use std::num::NonZeroU32;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::{borrow::Cow, io, ops::RangeInclusive, path::PathBuf, sync::Arc, time::Instant};

mod hyperlinks;

use alacritty_terminal::{
    event::{Event as AlacTermEvent, EventListener, Notify, WindowSize},
    event_loop::{EventLoop, Msg, Notifier},
    grid::{Dimensions, Grid, GridIterator, Row, Scroll as AlacScroll},
    index::{Boundary, Column, Direction as AlacDirection, Line, Point as AlacPoint},
    selection::{
        Selection as AlacSelection, SelectionRange as AlacSelectionRange,
        SelectionType as AlacSelectionType,
    },
    sync::FairMutex,
    term::{
        Config, Osc52, RenderableCursor, SEMANTIC_ESCAPE_CHARS, Term, TermMode,
        cell::{Cell as AlacCell, Flags, Hyperlink as AlacHyperlink},
        search::{Match, RegexIter, RegexSearch},
    },
    tty,
    vi_mode::{ViModeCursor, ViMotion as AlacViMotion},
    vte::ansi::{
        ClearMode, CursorShape as AlacCursorShape, CursorStyle as AlacCursorStyle,
        NamedPrivateMode, PrivateMode,
    },
};
use anyhow::{Context as _, Result};
use futures::channel::mpsc::UnboundedSender;
use parking_lot::Mutex;
use util::paths::PathStyle;
use vte::ansi::{Handler, LineClearMode, Processor, Rgb, StdSyncHandler};
#[cfg(target_os = "windows")]
use windows::Win32::{Foundation::HANDLE, System::Threading::GetProcessId};

use crate::{
    CapturedOutput, Cell, Color, Content, Cursor, CursorShape, GridLinesChange, HoveredWord,
    Hyperlink, HyperlinkData, IndexedCell, Modes, Point, PtyEvent, Range, RenderableCells, Scroll,
    Search, Selection, SelectionRange, SelectionSide, SelectionType, TerminalBackendEvent,
    TerminalBounds, ViMotion,
    pty_info::ProcessIdGetter,
    terminal_settings::{AlternateScroll, CursorShape as SettingsCursorShape},
};

pub(super) use hyperlinks::{HyperlinkMatch, RegexSearches};

pub(super) type AlacrittyPty = tty::Pty;
pub(super) type AlacrittyTerm = Term<ZedListener>;
pub(super) type AlacrittyTermConfig = Config;
pub(super) type AlacrittyTermLock = FairMutex<AlacrittyTerm>;
pub(super) type AlacrittyCell = AlacCell;
pub(super) type AlacrittyGridIterator<'a> = GridIterator<'a, AlacCell>;
pub(super) type AlacrittyHyperlink = AlacHyperlink;

#[derive(Clone)]
pub(super) struct ZedListener {
    sender: UnboundedSender<PtyEvent>,
    generation: u64,
}

#[derive(Clone, Debug)]
pub(super) struct AlacrittySearch {
    search: RegexSearch,
}

#[cfg(unix)]
impl From<&AlacrittyPty> for ProcessIdGetter {
    fn from(pty: &AlacrittyPty) -> Self {
        Self::new(pty.file().as_raw_fd(), pty.child().id())
    }
}

#[cfg(windows)]
impl From<&AlacrittyPty> for ProcessIdGetter {
    fn from(pty: &AlacrittyPty) -> Self {
        let child = pty.child_watcher();
        let handle = child.raw_handle();
        let fallback_pid = child.pid().unwrap_or_else(|| unsafe {
            NonZeroU32::new_unchecked(GetProcessId(HANDLE(handle as _)))
        });

        Self::new(handle as i32, u32::from(fallback_pid))
    }
}

pub(super) struct PtySender {
    inner: PtySenderInner,
}

enum PtySenderInner {
    EventLoop(Notifier),
    #[cfg(unix)]
    Pump(pump::PumpSender),
}

impl PtySender {
    pub(super) fn notify(&self, input: impl Into<Cow<'static, [u8]>>) {
        match &self.inner {
            PtySenderInner::EventLoop(notifier) => notifier.notify(input),
            #[cfg(unix)]
            PtySenderInner::Pump(pump) => {
                pump.send(pump::Message::Input(input.into().into_owned()))
            }
        }
    }

    pub(super) fn resize(&self, bounds: TerminalBounds) {
        match &self.inner {
            PtySenderInner::EventLoop(notifier) => {
                if let Err(error) = notifier
                    .0
                    .send(Msg::Resize(window_size_from_terminal_bounds(bounds)))
                {
                    log::error!("failed to resize alacritty pty: {error}");
                }
            }
            #[cfg(unix)]
            PtySenderInner::Pump(pump) => pump.send(pump::Message::Resize(bounds)),
        }
    }

    pub(super) fn shutdown(&self) {
        match &self.inner {
            PtySenderInner::EventLoop(notifier) => {
                if let Err(error) = notifier.0.send(Msg::Shutdown) {
                    log::debug!("failed to shut down alacritty pty loop: {error}");
                }
            }
            #[cfg(unix)]
            PtySenderInner::Pump(pump) => pump.send(pump::Message::Shutdown),
        }
    }
}

/// Reads the pty for terminals whose raw output must be captured: alacritty's
/// event loop does not expose the bytes it reads, so this loop owns the read
/// side, forwarding bytes for capture and feeding the same emulator.
#[cfg(unix)]
mod pump {
    use std::{
        collections::VecDeque,
        fs::File,
        io::{self, ErrorKind, Read as _, Write as _},
        os::fd::AsRawFd as _,
        os::unix::net::UnixStream,
        sync::Arc,
        time::Instant,
    };

    use alacritty_terminal::{
        event::OnResize as _,
        tty::{ChildEvent, EventedPty as _},
    };
    use anyhow::{Context as _, Result};
    use futures::channel::mpsc::UnboundedSender;
    use parking_lot::Mutex;
    use util::ResultExt as _;

    use super::{
        AlacrittyPty, AlacrittyTermLock, CaptureStream, OutputParser, PtyEvent, SharedCapture,
        TerminalBackendEvent, TerminalBounds, window_size_from_terminal_bounds,
    };

    const READ_BUFFER_BYTES: usize = 64 * 1024;

    pub(super) enum Message {
        Input(Vec<u8>),
        Resize(TerminalBounds),
        Shutdown,
    }

    pub(super) struct PumpSender {
        messages: Arc<Mutex<VecDeque<Message>>>,
        wake: UnixStream,
    }

    impl PumpSender {
        pub(super) fn send(&self, message: Message) {
            self.messages.lock().push_back(message);
            let mut wake = [0u8];
            match (&self.wake).write(&mut wake) {
                // A full socket already holds a pending wakeup.
                Err(error) if error.kind() != ErrorKind::WouldBlock => {
                    log::debug!("failed to wake pty read loop: {error}");
                }
                _ => {}
            }
        }
    }

    pub(super) fn spawn(
        term: Arc<AlacrittyTermLock>,
        events_tx: UnboundedSender<PtyEvent>,
        pty: AlacrittyPty,
        capture: SharedCapture,
    ) -> Result<PumpSender> {
        let (wake_rx, wake) = UnixStream::pair().context("failed to create pty wake socket")?;
        wake_rx
            .set_nonblocking(true)
            .context("failed to configure pty wake socket")?;
        wake.set_nonblocking(true)
            .context("failed to configure pty wake socket")?;
        let reader = pty.file().try_clone().context("failed to clone pty file")?;
        let messages = Arc::new(Mutex::new(VecDeque::new()));

        std::thread::Builder::new()
            .name("pty reader".to_string())
            .spawn({
                let messages = messages.clone();
                move || run(term, events_tx, pty, reader, messages, wake_rx, capture)
            })
            .context("failed to spawn pty reader")?;

        Ok(PumpSender { messages, wake })
    }

    fn run(
        term: Arc<AlacrittyTermLock>,
        events_tx: UnboundedSender<PtyEvent>,
        mut pty: AlacrittyPty,
        reader: File,
        messages: Arc<Mutex<VecDeque<Message>>>,
        wake: UnixStream,
        capture: SharedCapture,
    ) {
        let mut parser = OutputParser::new();
        let mut buffer = [0u8; READ_BUFFER_BYTES];
        let mut input: Vec<u8> = Vec::new();
        let mut read_closed = false;
        let mut exit = None;
        // Drain queued PTY data, but do not follow a continuously writing descendant forever.
        let mut drain_remaining: usize = 1024 * 1024;

        loop {
            // Only wait for writability while input is pending, otherwise the
            // pty is writable on every iteration and the loop spins.
            let pty_events = libc::POLLIN | if input.is_empty() { 0 } else { libc::POLLOUT };
            let mut fds = [
                libc::pollfd {
                    fd: if read_closed { -1 } else { reader.as_raw_fd() },
                    events: pty_events,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // Alacritty keeps the SIGCHLD descriptor private. Check it even when
            // a descendant holds the slave open, or the child closed its fds early.
            if exit.is_none() {
                exit = pty.next_child_event();
            }
            let timeout = if exit.is_some() {
                0
            } else {
                poll_timeout_ms(&parser)
            };
            if let Err(error) = poll(&mut fds, timeout) {
                log::error!("pty read loop failed to wait for events: {error}");
                break;
            }

            if parser
                .sync_deadline()
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                // A synchronized update timed out without a closing CSI, so its
                // bytes would otherwise stay buffered out of the grid forever.
                parser.stop_sync(&mut term.lock());
                capture.stop_sync(CaptureStream::Stdout);
                send_event(&events_tx, TerminalBackendEvent::Wakeup);
            }

            if fds[1].revents != 0 {
                drain(&wake);
                while let Some(message) = messages.lock().pop_front() {
                    match message {
                        Message::Input(bytes) => input.extend_from_slice(&bytes),
                        Message::Resize(bounds) => {
                            pty.on_resize(window_size_from_terminal_bounds(bounds));
                        }
                        Message::Shutdown => return,
                    }
                }
            }

            if !read_closed && !input.is_empty() {
                match (&reader).write(&input) {
                    Ok(written) => {
                        input.drain(..written);
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => {
                        log::debug!("failed to write to pty: {error}");
                        input.clear();
                    }
                }
            }

            if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                match (&reader).read(&mut buffer) {
                    Ok(0) => read_closed = true,
                    Ok(count) => {
                        forward(&events_tx, &term, &capture, &mut parser, &buffer[..count]);
                        if exit.is_some() {
                            drain_remaining = drain_remaining.saturating_sub(count);
                            if drain_remaining == 0 {
                                break;
                            }
                        }
                        continue;
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => read_closed = true,
                    Err(error) => {
                        log::warn!("failed to read from pty: {error}");
                        read_closed = true;
                    }
                }
            }
            if exit.is_some() {
                break;
            }
        }

        if parser.sync_deadline().is_some() {
            parser.stop_sync(&mut term.lock());
            capture.stop_sync(CaptureStream::Stdout);
        }
        if let Some(ChildEvent::Exited(Some(status))) = exit {
            send_event(&events_tx, TerminalBackendEvent::ChildExit(status));
        }
        // Emits `Event::Exit` through the term listener.
        term.lock().exit();
        send_event(&events_tx, TerminalBackendEvent::Wakeup);
    }

    fn forward(
        events_tx: &UnboundedSender<PtyEvent>,
        term: &Arc<AlacrittyTermLock>,
        capture: &SharedCapture,
        parser: &mut OutputParser,
        bytes: &[u8],
    ) {
        // Capture on the reader side so the raw output never queues up in the
        // event channel behind a busy foreground.
        capture.feed(CaptureStream::Stdout, bytes);
        // Keep the grid lock out of the event channel: the foreground drains it.
        parser.advance(&mut term.lock(), bytes);
        send_event(events_tx, TerminalBackendEvent::Wakeup);
    }

    fn send_event(events_tx: &UnboundedSender<PtyEvent>, event: TerminalBackendEvent) {
        events_tx
            .unbounded_send(PtyEvent::Event(event, 0))
            .log_err();
    }

    fn poll(fds: &mut [libc::pollfd; 2], timeout_ms: libc::c_int) -> io::Result<()> {
        // SAFETY: `fds` is a valid array of `pollfd` of the given length.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(())
    }

    fn poll_timeout_ms(parser: &OutputParser) -> libc::c_int {
        const CHILD_CHECK_MS: libc::c_int = 100;
        match parser.sync_deadline() {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(CHILD_CHECK_MS as u128) as libc::c_int,
            None => CHILD_CHECK_MS,
        }
    }

    fn drain(mut socket: &UnixStream) {
        let mut buffer = [0u8; 256];
        // A full socket already holds a pending wakeup, so keep reading until it
        // would block.
        while matches!(socket.read(&mut buffer), Ok(count) if count > 0) {}
    }
}
fn window_size_from_terminal_bounds(bounds: TerminalBounds) -> WindowSize {
    WindowSize {
        num_lines: bounds.num_lines() as u16,
        num_cols: bounds.num_columns() as u16,
        cell_width: f32::from(bounds.cell_width()) as u16,
        cell_height: f32::from(bounds.line_height()) as u16,
    }
}

pub(super) fn display_only_term_config(
    scrolling_history: usize,
    cursor_shape: SettingsCursorShape,
) -> AlacrittyTermConfig {
    Config {
        scrolling_history,
        default_cursor_style: alacritty_cursor_style(cursor_shape),
        semantic_escape_chars: format!("{SEMANTIC_ESCAPE_CHARS}─"),
        osc52: Osc52::Disabled,
        ..Config::default()
    }
}

pub(super) fn pty_term_config(
    scrolling_history: usize,
    cursor_shape: SettingsCursorShape,
) -> AlacrittyTermConfig {
    Config {
        scrolling_history,
        default_cursor_style: alacritty_cursor_style(cursor_shape),
        semantic_escape_chars: format!("{SEMANTIC_ESCAPE_CHARS}─"),
        ..Config::default()
    }
}

pub(super) fn set_default_cursor_style(
    config: &mut AlacrittyTermConfig,
    cursor_shape: SettingsCursorShape,
) {
    config.default_cursor_style = alacritty_cursor_style(cursor_shape);
}

// One extra history row distinguishes filling the budget from overflowing it,
// even for identical rows, terminal escapes and wide characters.
pub(super) fn grid_config(config: &AlacrittyTermConfig, budgeted: bool) -> AlacrittyTermConfig {
    let mut grid = config.clone();
    if budgeted && grid.scrolling_history > 0 {
        grid.scrolling_history += 1;
    }
    grid
}

pub(super) fn apply_config(term: &AlacrittyTermLock, config: &AlacrittyTermConfig) {
    term.lock().set_options(config.clone());
}

#[cfg(not(windows))]
pub(super) fn current_child_signal_mask() -> io::Result<tty::SignalMask> {
    tty::SignalMask::current()
}

pub(super) fn pty_options(
    shell: Option<(String, Vec<String>)>,
    working_directory: Option<PathBuf>,
    env: impl IntoIterator<Item = (String, String)>,
    #[cfg(not(windows))] child_signal_mask: Option<tty::SignalMask>,
    #[cfg(windows)] escape_args: bool,
) -> tty::Options {
    tty::Options {
        shell: shell.map(|(program, args)| tty::Shell::new(program, args)),
        working_directory,
        drain_on_exit: true,
        env: env.into_iter().collect(),
        #[cfg(not(windows))]
        child_signal_mask,
        #[cfg(windows)]
        escape_args,
    }
}

pub(super) fn open_pty(
    options: &tty::Options,
    bounds: TerminalBounds,
    window_id: u64,
) -> io::Result<AlacrittyPty> {
    tty::new(options, window_size_from_terminal_bounds(bounds), window_id)
}

pub(super) fn new_term(
    config: &AlacrittyTermConfig,
    bounds: TerminalBounds,
    events_tx: UnboundedSender<PtyEvent>,
    alternate_scroll: AlternateScroll,
    generation: u64,
) -> Arc<AlacrittyTermLock> {
    let mut term = Term::new(
        config.clone(),
        &bounds,
        ZedListener {
            sender: events_tx,
            generation,
        },
    );

    if let AlternateScroll::Off = alternate_scroll {
        term.unset_private_mode(PrivateMode::Named(NamedPrivateMode::AlternateScroll));
    }

    Arc::new(FairMutex::new(term))
}

pub(super) fn spawn_event_loop(
    term: Arc<AlacrittyTermLock>,
    events_tx: UnboundedSender<PtyEvent>,
    pty: AlacrittyPty,
    drain_on_exit: bool,
    capture: Option<SharedCapture>,
) -> Result<PtySender> {
    #[cfg(unix)]
    if let Some(capture) = capture {
        let pump = pump::spawn(term, events_tx, pty, capture)?;
        return Ok(PtySender {
            inner: PtySenderInner::Pump(pump),
        });
    }

    let event_loop = EventLoop::new(
        term,
        ZedListener {
            sender: events_tx,
            generation: 0,
        },
        pty,
        drain_on_exit,
        false,
    )
    .context("failed to create event loop")?;
    let pty_tx = event_loop.channel();
    let _io_thread = event_loop.spawn();

    Ok(PtySender {
        inner: PtySenderInner::EventLoop(Notifier(pty_tx)),
    })
}

pub(super) fn resize(term: &mut AlacrittyTerm, bounds: TerminalBounds) {
    term.resize(bounds);
}

pub(super) fn display_offset(term: &AlacrittyTerm) -> usize {
    term.grid().display_offset()
}

pub(super) fn history_size(term: &AlacrittyTerm) -> usize {
    term.history_size()
}

pub(super) fn columns(term: &AlacrittyTerm) -> usize {
    use alacritty_terminal::grid::Dimensions as _;
    term.columns()
}

#[cfg(test)]
/// Text of the oldest retained history row, once the grid's history has
/// reached `grid_limit`. While the history sits below the cap no row can be
/// lost, so `None` is returned; a changing oldest row in a history at the cap
/// is what a real scrollback eviction looks like.
pub(super) fn oldest_history_row_text(term: &AlacrittyTerm, grid_limit: usize) -> Option<String> {
    use alacritty_terminal::grid::Dimensions as _;
    if grid_limit == 0 || history_size(term) != grid_limit {
        return None;
    }
    let grid = term.grid();
    let line = grid.topmost_line();
    // A prefix is enough to tell rows apart; bounding it keeps the per-wakeup
    // scan cheap on very wide grids.
    let probe_columns = grid.columns().min(256);
    let mut text = String::with_capacity(probe_columns);
    for column in 0..probe_columns {
        text.push(grid[line][Column(column)].c);
    }
    Some(text.trim_end().to_string())
}

pub(super) fn cursor_line(term: &AlacrittyTerm) -> i32 {
    term.grid().cursor.point.line.0
}

pub(super) fn cursor_blinking(term: &AlacrittyTerm) -> bool {
    term.cursor_style().blinking
}

/// A color set by the running program (OSC 4/10/11), if any.
pub(super) fn palette_color(term: &AlacrittyTerm, index: usize) -> Option<Rgb> {
    term.colors()[index]
}

pub(super) fn renderable_cells(term: &AlacrittyTerm) -> RenderableCells<'_> {
    RenderableCells::new(term.renderable_content().display_iter)
}

/// Feeds output that doesn't come through the PTY event loop into a terminal.
pub(super) struct OutputParser(Processor<StdSyncHandler>);

impl OutputParser {
    pub(super) fn new() -> Self {
        Self(Processor::new())
    }

    pub(super) fn advance(&mut self, term: &mut AlacrittyTerm, bytes: &[u8]) {
        self.0.advance(term, bytes);
    }

    pub(super) fn sync_deadline(&self) -> Option<Instant> {
        self.0.sync_timeout().sync_timeout()
    }

    pub(super) fn stop_sync(&mut self, term: &mut AlacrittyTerm) {
        self.0.stop_sync(term);
    }
}

const CAPTURE_HEAD_BYTES: usize = 256 * 1024;
const CAPTURE_TAIL_BYTES: usize = 256 * 1024;
const CAPTURE_TAIL_SLACK_BYTES: usize = 64 * 1024;
/// Bounds a single unterminated line (a program writing one endless line).
const CAPTURE_LINE_CHARS: usize = 64 * 1024;

/// Width-independent plain-text capture of a terminal's byte stream.
///
/// The 2D grid pads and wraps text to the window width, so reading it back
/// would make agent-facing text depend on the window size.
///
/// The capture is fed on the reader side and shared with the terminal, so a
/// slow foreground cannot make the raw output pile up in the event channel.
#[derive(Clone)]
pub(super) struct SharedCapture {
    inner: Arc<Mutex<SharedCaptureInner>>,
}

/// The pipe a chunk of raw bytes came from. Each stream advances its own
/// processor, so an escape sequence split across a read cannot corrupt the
/// other stream's text.
#[derive(Clone, Copy)]
pub(super) enum CaptureStream {
    Stdout,
    Stderr,
}

impl CaptureStream {
    const COUNT: usize = 2;

    fn index(self) -> usize {
        match self {
            Self::Stdout => 0,
            Self::Stderr => 1,
        }
    }
}

struct SharedCaptureInner {
    text: CaptureText,
    streams: [CaptureState; CaptureStream::COUNT],
    /// Set when the stream used cursor addressing this plain-text capture
    /// cannot represent (`CSI 4D`, cursor-up). The caller then prefers the
    /// rendered grid while it still holds the output.
    cursor_edits: bool,
}

struct CaptureState {
    // Parsers reserve ~2 MiB each, so they are dropped once the process exits
    // and only the captured text is retained.
    parser: Option<Processor<StdSyncHandler>>,
    line: Vec<char>,
    column: usize,
}

impl CaptureState {
    fn new() -> Self {
        Self {
            parser: None,
            line: Vec::new(),
            column: 0,
        }
    }
}

impl SharedCapture {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SharedCaptureInner {
                text: CaptureText::default(),
                streams: std::array::from_fn(|_| CaptureState::new()),
                cursor_edits: false,
            })),
        }
    }

    pub(super) fn feed(&self, stream: CaptureStream, bytes: &[u8]) {
        let mut inner = self.inner.lock();
        let SharedCaptureInner {
            text,
            streams,
            cursor_edits,
        } = &mut *inner;
        let CaptureState {
            parser,
            line,
            column,
        } = &mut streams[stream.index()];
        let parser = parser.get_or_insert_with(Processor::new);
        let mut sink = CaptureSink {
            line,
            column,
            text,
            cursor_edits,
        };
        parser.advance(&mut sink, bytes);
    }

    /// Flushes bytes held back by an open synchronized-update window so the
    /// capture sees the same payload the grid receives on the deadline.
    pub(super) fn stop_sync(&self, stream: CaptureStream) {
        let mut inner = self.inner.lock();
        let SharedCaptureInner {
            text,
            streams,
            cursor_edits,
        } = &mut *inner;
        let state = &mut streams[stream.index()];
        if let Some(parser) = state.parser.as_mut() {
            let mut sink = CaptureSink {
                line: &mut state.line,
                column: &mut state.column,
                text,
                cursor_edits,
            };
            parser.stop_sync(&mut sink);
        }
    }

    pub(super) fn reset(&self) {
        let mut inner = self.inner.lock();
        *inner = SharedCaptureInner {
            text: CaptureText::default(),
            streams: std::array::from_fn(|_| CaptureState::new()),
            cursor_edits: false,
        };
    }

    /// Frees the per-stream parsers once the process is gone. The captured text
    /// survives; a later feed recreates a parser.
    pub(super) fn drop_parsers(&self) {
        let mut inner = self.inner.lock();
        for state in &mut inner.streams {
            state.parser = None;
        }
    }

    pub(super) fn has_cursor_edits(&self) -> bool {
        self.inner.lock().cursor_edits
    }

    #[cfg(test)]
    fn parsers_resident(&self) -> bool {
        self.inner
            .lock()
            .streams
            .iter()
            .any(|state| state.parser.is_some())
    }

    pub(super) fn snapshot(&self) -> CapturedOutput {
        let inner = self.inner.lock();
        let mut copy = inner.text.clone();
        for state in &inner.streams {
            let line: String = state.line.iter().collect();
            copy.append(&line);
        }
        copy.into_output()
    }
}

#[derive(Clone, Default)]
struct CaptureText {
    head: String,
    tail: String,
    middle_omitted: bool,
    total_bytes: usize,
}

impl CaptureText {
    fn append(&mut self, text: &str) {
        self.total_bytes += text.len();
        let mut rest = text;
        // Once bytes have moved into the tail, the head must stop growing: the
        // head is the stream's prefix and the tail its suffix, and appending
        // more to the head would duplicate bytes the tail already holds.
        if self.tail.is_empty() && !self.middle_omitted && self.head.len() < CAPTURE_HEAD_BYTES {
            let mut take = (CAPTURE_HEAD_BYTES - self.head.len()).min(rest.len());
            while take > 0 && !rest.is_char_boundary(take) {
                take -= 1;
            }
            self.head.push_str(&rest[..take]);
            rest = &rest[take..];
        }
        if rest.is_empty() {
            return;
        }
        self.tail.push_str(rest);
        self.trim_tail();
    }

    fn trim_tail(&mut self) {
        if self.tail.len() <= CAPTURE_TAIL_BYTES + CAPTURE_TAIL_SLACK_BYTES {
            return;
        }
        let mut drop = self.tail.len() - CAPTURE_TAIL_BYTES;
        while drop < self.tail.len() && !self.tail.is_char_boundary(drop) {
            drop += 1;
        }
        self.tail.drain(..drop);
        self.middle_omitted = true;
    }

    fn into_output(self) -> CapturedOutput {
        CapturedOutput {
            head: self.head,
            tail: self.tail,
            middle_omitted: self.middle_omitted,
            total_bytes: self.total_bytes,
        }
    }
}

/// Writes one stream's parsed characters into that stream's line buffer and the
/// shared capture text.
struct CaptureSink<'a> {
    line: &'a mut Vec<char>,
    column: &'a mut usize,
    text: &'a mut CaptureText,
    cursor_edits: &'a mut bool,
}

impl Handler for CaptureSink<'_> {
    fn input(&mut self, c: char) {
        if self.line.len() <= *self.column {
            // The cursor sits past the written content (e.g. after `CSI 2 K`
            // cleared the line without moving the cursor), so pad with the
            // blanks the grid would show before writing at this column.
            self.line.resize(*self.column, ' ');
            self.line.push(c);
        } else {
            self.line[*self.column] = c;
        }
        *self.column += 1;
        if self.line.len() >= CAPTURE_LINE_CHARS {
            let line: String = self.line.drain(..).collect();
            *self.column = 0;
            self.text.append(&line);
        }
    }

    fn linefeed(&mut self) {
        let line: String = self.line.drain(..).collect();
        *self.column = 0;
        self.text.append(&line);
        self.text.append("\n");
    }

    fn carriage_return(&mut self) {
        *self.column = 0;
    }

    fn backspace(&mut self) {
        // Backspace only moves the cursor left; the next printable character
        // overwrites the cell, matching the grid.
        *self.column = self.column.saturating_sub(1);
    }

    fn put_tab(&mut self, count: u16) {
        for _ in 0..count {
            self.input('\t');
        }
    }

    fn clear_line(&mut self, mode: LineClearMode) {
        match mode {
            LineClearMode::All => self.line.clear(),
            LineClearMode::Right => {
                self.line.truncate((*self.column).min(self.line.len()));
            }
            LineClearMode::Left => {
                // Erases through the cursor column, so pad the cursor region
                // first when it sits past the written content.
                if self.line.len() < *self.column {
                    self.line.resize(*self.column, ' ');
                }
                let erased = (*self.column + 1).min(self.line.len());
                for cell in &mut self.line[..erased] {
                    *cell = ' ';
                }
            }
        }
    }

    fn reset_state(&mut self) {
        self.line.clear();
        *self.column = 0;
        *self.text = CaptureText::default();
    }

    // Cursor addressing is what this flat capture cannot replay. Recording it
    // lets the caller fall back to the rendered grid, which applies the edits.
    fn goto(&mut self, _line: i32, _col: usize) {
        *self.cursor_edits = true;
    }

    fn goto_line(&mut self, _line: i32) {
        *self.cursor_edits = true;
    }

    fn goto_col(&mut self, _col: usize) {
        *self.cursor_edits = true;
    }

    fn move_up(&mut self, _rows: usize) {
        *self.cursor_edits = true;
    }

    fn move_down(&mut self, _rows: usize) {
        *self.cursor_edits = true;
    }

    fn move_forward(&mut self, _cols: usize) {
        *self.cursor_edits = true;
    }

    fn move_backward(&mut self, _cols: usize) {
        *self.cursor_edits = true;
    }

    fn clear_screen(&mut self, _mode: ClearMode) {
        *self.cursor_edits = true;
    }
}

/// Updates the grid's scrollback capacity, applying alacritty options only when
/// the limit actually changes (full damage is otherwise unnecessary).
pub(super) fn set_scrolling_history(
    term: &mut AlacrittyTerm,
    config: &mut AlacrittyTermConfig,
    lines: usize,
) {
    if config.scrolling_history != lines {
        config.scrolling_history = lines;
        term.set_options(grid_config(config, true));
    }
}

pub(super) fn scroll_display(term: &mut AlacrittyTerm, scroll: Scroll) {
    term.scroll_display(scroll.to_alacritty());
}

pub(super) fn set_selection(term: &mut AlacrittyTerm, selection: Option<&Selection>) {
    term.selection = selection.map(Selection::to_alacritty);
}

pub(super) fn update_selection(
    term: &mut AlacrittyTerm,
    point: Point,
    side: SelectionSide,
) -> bool {
    let Some(mut selection) = term.selection.take() else {
        return false;
    };
    selection.update(point.to_alacritty(), side.to_alacritty());
    term.selection = Some(selection);
    true
}

pub(super) fn selection_text(term: &AlacrittyTerm) -> Option<String> {
    term.selection_to_string()
}

pub(super) fn scroll_to_point(term: &mut AlacrittyTerm, point: Point) {
    term.scroll_to_point(point.to_alacritty());
}

pub(super) fn vi_goto_point(term: &mut AlacrittyTerm, point: Point) {
    term.vi_goto_point(point.to_alacritty());
}

pub(super) fn toggle_vi_mode(term: &mut AlacrittyTerm) {
    term.toggle_vi_mode();
}

pub(super) fn vi_motion(term: &mut AlacrittyTerm, motion: ViMotion) {
    term.vi_motion(motion.to_alacritty());
}

fn alacritty_cursor_style(cursor_shape: SettingsCursorShape) -> AlacCursorStyle {
    AlacCursorStyle {
        shape: alacritty_cursor_shape(cursor_shape),
        blinking: false,
    }
}

fn alacritty_cursor_shape(cursor_shape: SettingsCursorShape) -> AlacCursorShape {
    match cursor_shape {
        SettingsCursorShape::Block => AlacCursorShape::Block,
        SettingsCursorShape::Underline => AlacCursorShape::Underline,
        SettingsCursorShape::Bar => AlacCursorShape::Beam,
        SettingsCursorShape::Hollow => AlacCursorShape::HollowBlock,
    }
}

impl Dimensions for TerminalBounds {
    /// Note: this is supposed to be for the back buffer's length,
    /// but we exclusively use it to resize the terminal, which does not
    /// use this method. We still have to implement it for the trait though,
    /// hence, this comment.
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.num_lines()
    }

    fn columns(&self) -> usize {
        self.num_columns()
    }
}

impl From<AlacTermEvent> for TerminalBackendEvent {
    fn from(event: AlacTermEvent) -> Self {
        match event {
            AlacTermEvent::MouseCursorDirty => Self::MouseCursorDirty,
            AlacTermEvent::Title(title) => Self::Title(title),
            AlacTermEvent::ResetTitle => Self::ResetTitle,
            AlacTermEvent::ClipboardStore(_, data) => Self::ClipboardStore(data),
            AlacTermEvent::ClipboardLoad(_, format) => Self::ClipboardLoad(format),
            AlacTermEvent::ColorRequest(index, format) => Self::ColorRequest(index, format),
            AlacTermEvent::PtyWrite(output) => Self::PtyWrite(output),
            AlacTermEvent::TextAreaSizeRequest(format) => {
                Self::TextAreaSizeRequest(Arc::new(move |bounds| {
                    format(window_size_from_terminal_bounds(bounds))
                }))
            }
            AlacTermEvent::CursorBlinkingChange => Self::CursorBlinkingChange,
            AlacTermEvent::Wakeup => Self::Wakeup,
            AlacTermEvent::Bell => Self::Bell,
            AlacTermEvent::Exit => Self::Exit,
            AlacTermEvent::ChildExit(status) => Self::ChildExit(status),
        }
    }
}

impl EventListener for ZedListener {
    fn send_event(&self, event: AlacTermEvent) {
        self.sender
            .unbounded_send(PtyEvent::Event(event.into(), self.generation))
            .ok();
    }
}

impl Scroll {
    fn to_alacritty(self) -> AlacScroll {
        match self {
            Self::Delta(delta) => AlacScroll::Delta(delta),
            Self::PageUp => AlacScroll::PageUp,
            Self::PageDown => AlacScroll::PageDown,
            Self::Top => AlacScroll::Top,
            Self::Bottom => AlacScroll::Bottom,
        }
    }
}

impl ViMotion {
    fn to_alacritty(self) -> AlacViMotion {
        match self {
            Self::Up => AlacViMotion::Up,
            Self::Down => AlacViMotion::Down,
            Self::Left => AlacViMotion::Left,
            Self::Right => AlacViMotion::Right,
            Self::First => AlacViMotion::First,
            Self::Last => AlacViMotion::Last,
            Self::FirstOccupied => AlacViMotion::FirstOccupied,
            Self::High => AlacViMotion::High,
            Self::Middle => AlacViMotion::Middle,
            Self::Low => AlacViMotion::Low,
            Self::WordLeft => AlacViMotion::WordLeft,
            Self::WordRight => AlacViMotion::WordRight,
            Self::WordRightEnd => AlacViMotion::WordRightEnd,
            Self::Bracket => AlacViMotion::Bracket,
            Self::ParagraphUp => AlacViMotion::ParagraphUp,
            Self::ParagraphDown => AlacViMotion::ParagraphDown,
        }
    }
}

impl Search {
    pub fn new(search: &str) -> Option<Self> {
        Some(Self {
            search: AlacrittySearch {
                search: RegexSearch::new(search).ok()?,
            },
        })
    }

    fn into_alacritty(self) -> RegexSearch {
        self.search.search
    }
}

impl SelectionSide {
    fn to_alacritty(self) -> AlacDirection {
        match self {
            Self::Left => AlacDirection::Left,
            Self::Right => AlacDirection::Right,
        }
    }
}

impl SelectionType {
    fn to_alacritty(self) -> AlacSelectionType {
        match self {
            Self::Simple => AlacSelectionType::Simple,
            Self::Semantic => AlacSelectionType::Semantic,
            Self::Lines => AlacSelectionType::Lines,
        }
    }
}

impl Selection {
    fn to_alacritty(&self) -> AlacSelection {
        let mut selection = AlacSelection::new(
            self.ty.to_alacritty(),
            self.start.point.to_alacritty(),
            self.start.side.to_alacritty(),
        );
        if self.start.point != self.end.point || self.start.side != self.end.side {
            selection.update(self.end.point.to_alacritty(), self.end.side.to_alacritty());
        }
        selection
    }
}

impl Hyperlink {
    pub fn new<T: ToString>(id: Option<T>, uri: String) -> Self {
        Self {
            data: HyperlinkData::Owned {
                id: id.map(|id| Arc::from(id.to_string())),
                uri: Arc::from(uri),
            },
        }
    }

    pub fn id(&self) -> Option<&str> {
        match &self.data {
            HyperlinkData::Alacritty(hyperlink) => Some(hyperlink.id()),
            HyperlinkData::Owned { id, .. } => id.as_deref(),
        }
    }

    pub fn uri(&self) -> &str {
        match &self.data {
            HyperlinkData::Alacritty(hyperlink) => hyperlink.uri(),
            HyperlinkData::Owned { uri, .. } => uri,
        }
    }

    fn from_alacritty(hyperlink: AlacHyperlink) -> Self {
        Self {
            data: HyperlinkData::Alacritty(hyperlink),
        }
    }
}

fn terminal_hyperlink_from_alacritty(hyperlink: AlacHyperlink) -> Hyperlink {
    Hyperlink::from_alacritty(hyperlink)
}

impl From<Hyperlink> for AlacHyperlink {
    fn from(hyperlink: Hyperlink) -> Self {
        match hyperlink.data {
            HyperlinkData::Alacritty(hyperlink) => hyperlink,
            HyperlinkData::Owned { id, uri } => Self::new(id.as_deref(), uri.to_string()),
        }
    }
}

fn terminal_cell_from_alacritty(cell: &AlacCell) -> Cell {
    Cell { cell: cell.clone() }
}

impl Cell {
    #[inline]
    pub fn character(&self) -> char {
        self.cell.c
    }

    #[cfg(test)]
    pub(crate) fn set_character(&mut self, character: char) {
        self.cell.c = character;
    }

    #[inline]
    pub fn foreground(&self) -> Color {
        self.cell.fg
    }

    #[inline]
    pub fn background(&self) -> Color {
        self.cell.bg
    }

    #[inline]
    pub fn zerowidth(&self) -> Option<&[char]> {
        self.cell.zerowidth()
    }

    #[cfg(test)]
    pub(crate) fn push_zerowidth(&mut self, character: char) {
        self.cell.push_zerowidth(character);
    }

    #[inline]
    pub fn hyperlink(&self) -> Option<Hyperlink> {
        self.cell.hyperlink().map(terminal_hyperlink_from_alacritty)
    }

    #[inline]
    pub fn is_inverse(&self) -> bool {
        self.cell.flags.contains(Flags::INVERSE)
    }

    #[inline]
    pub fn is_wide_char_spacer(&self) -> bool {
        self.cell.flags.contains(Flags::WIDE_CHAR_SPACER)
    }

    #[inline]
    pub fn is_dim(&self) -> bool {
        self.cell.flags.intersects(Flags::DIM)
    }

    #[inline]
    pub fn has_underline(&self) -> bool {
        self.cell.flags.intersects(Flags::ALL_UNDERLINES)
    }

    #[inline]
    pub fn has_undercurl(&self) -> bool {
        self.cell.flags.contains(Flags::UNDERCURL)
    }

    #[inline]
    pub fn has_strikeout(&self) -> bool {
        self.cell.flags.intersects(Flags::STRIKEOUT)
    }

    #[inline]
    pub fn is_bold(&self) -> bool {
        self.cell.flags.intersects(Flags::BOLD)
    }

    #[inline]
    pub fn is_italic(&self) -> bool {
        self.cell.flags.intersects(Flags::ITALIC)
    }

    #[inline]
    pub fn has_visible_style_modifier(&self) -> bool {
        self.cell
            .flags
            .intersects(Flags::ALL_UNDERLINES | Flags::INVERSE | Flags::STRIKEOUT)
    }
}

impl<'a> RenderableCells<'a> {
    pub(super) fn new(cells: GridIterator<'a, AlacCell>) -> Self {
        Self { cells }
    }
}

impl Iterator for RenderableCells<'_> {
    type Item = IndexedCell;

    fn next(&mut self) -> Option<Self::Item> {
        self.cells.next().map(|cell| IndexedCell {
            point: terminal_point_from_alacritty(cell.point),
            cell: terminal_cell_from_alacritty(cell.cell),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.cells.size_hint()
    }
}

impl Modes {
    #[cfg(test)]
    fn to_alacritty(self) -> TermMode {
        let mut mode = TermMode::empty();
        add_alacritty_mode(&mut mode, self, Self::APP_CURSOR, TermMode::APP_CURSOR);
        add_alacritty_mode(&mut mode, self, Self::APP_KEYPAD, TermMode::APP_KEYPAD);
        add_alacritty_mode(&mut mode, self, Self::SHOW_CURSOR, TermMode::SHOW_CURSOR);
        add_alacritty_mode(&mut mode, self, Self::LINE_WRAP, TermMode::LINE_WRAP);
        add_alacritty_mode(&mut mode, self, Self::ORIGIN, TermMode::ORIGIN);
        add_alacritty_mode(&mut mode, self, Self::INSERT, TermMode::INSERT);
        add_alacritty_mode(
            &mut mode,
            self,
            Self::LINE_FEED_NEW_LINE,
            TermMode::LINE_FEED_NEW_LINE,
        );
        add_alacritty_mode(&mut mode, self, Self::FOCUS_IN_OUT, TermMode::FOCUS_IN_OUT);
        add_alacritty_mode(
            &mut mode,
            self,
            Self::ALTERNATE_SCROLL,
            TermMode::ALTERNATE_SCROLL,
        );
        add_alacritty_mode(
            &mut mode,
            self,
            Self::BRACKETED_PASTE,
            TermMode::BRACKETED_PASTE,
        );
        add_alacritty_mode(&mut mode, self, Self::SGR_MOUSE, TermMode::SGR_MOUSE);
        add_alacritty_mode(&mut mode, self, Self::UTF8_MOUSE, TermMode::UTF8_MOUSE);
        add_alacritty_mode(&mut mode, self, Self::ALT_SCREEN, TermMode::ALT_SCREEN);
        add_alacritty_mode(
            &mut mode,
            self,
            Self::MOUSE_REPORT_CLICK,
            TermMode::MOUSE_REPORT_CLICK,
        );
        add_alacritty_mode(&mut mode, self, Self::MOUSE_DRAG, TermMode::MOUSE_DRAG);
        add_alacritty_mode(&mut mode, self, Self::MOUSE_MOTION, TermMode::MOUSE_MOTION);
        add_alacritty_mode(&mut mode, self, Self::VI, TermMode::VI);
        mode
    }
}

fn terminal_modes_from_alacritty(mode: TermMode) -> Modes {
    let mut terminal_modes = Modes::empty();
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::APP_CURSOR,
        Modes::APP_CURSOR,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::APP_KEYPAD,
        Modes::APP_KEYPAD,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::SHOW_CURSOR,
        Modes::SHOW_CURSOR,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::LINE_WRAP,
        Modes::LINE_WRAP,
    );
    add_terminal_mode(&mut terminal_modes, mode, TermMode::ORIGIN, Modes::ORIGIN);
    add_terminal_mode(&mut terminal_modes, mode, TermMode::INSERT, Modes::INSERT);
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::LINE_FEED_NEW_LINE,
        Modes::LINE_FEED_NEW_LINE,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::FOCUS_IN_OUT,
        Modes::FOCUS_IN_OUT,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::ALTERNATE_SCROLL,
        Modes::ALTERNATE_SCROLL,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::BRACKETED_PASTE,
        Modes::BRACKETED_PASTE,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::SGR_MOUSE,
        Modes::SGR_MOUSE,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::UTF8_MOUSE,
        Modes::UTF8_MOUSE,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::ALT_SCREEN,
        Modes::ALT_SCREEN,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::MOUSE_REPORT_CLICK,
        Modes::MOUSE_REPORT_CLICK,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::MOUSE_DRAG,
        Modes::MOUSE_DRAG,
    );
    add_terminal_mode(
        &mut terminal_modes,
        mode,
        TermMode::MOUSE_MOTION,
        Modes::MOUSE_MOTION,
    );
    add_terminal_mode(&mut terminal_modes, mode, TermMode::VI, Modes::VI);
    terminal_modes
}

fn add_terminal_mode(
    terminal_modes: &mut Modes,
    alacritty_modes: TermMode,
    alacritty_mode: TermMode,
    terminal_mode: Modes,
) {
    if alacritty_modes.contains(alacritty_mode) {
        terminal_modes.insert(terminal_mode);
    }
}

#[cfg(test)]
fn add_alacritty_mode(
    alacritty_modes: &mut TermMode,
    terminal_modes: Modes,
    terminal_mode: Modes,
    alacritty_mode: TermMode,
) {
    if terminal_modes.contains(terminal_mode) {
        alacritty_modes.insert(alacritty_mode);
    }
}

impl Cursor {
    fn from_alacritty(cursor: RenderableCursor) -> Self {
        Self {
            shape: terminal_cursor_shape_from_alacritty(cursor.shape),
            point: terminal_point_from_alacritty(cursor.point),
        }
    }
}

fn terminal_cursor_shape_from_alacritty(shape: AlacCursorShape) -> CursorShape {
    match shape {
        AlacCursorShape::Block => CursorShape::Block,
        AlacCursorShape::Underline => CursorShape::Underline,
        AlacCursorShape::Beam => CursorShape::Bar,
        AlacCursorShape::HollowBlock => CursorShape::HollowBlock,
        AlacCursorShape::Hidden => CursorShape::Hidden,
    }
}

impl Point {
    fn to_alacritty(self) -> AlacPoint {
        AlacPoint::new(Line(self.line), Column(self.column))
    }
}

fn terminal_point_from_alacritty(point: AlacPoint) -> Point {
    Point {
        line: point.line.0,
        column: point.column.0,
    }
}

impl Range {
    #[cfg(test)]
    fn to_alacritty(self) -> RangeInclusive<AlacPoint> {
        self.start.to_alacritty()..=self.end.to_alacritty()
    }

    fn from_alacritty(range: RangeInclusive<AlacPoint>) -> Self {
        Self {
            start: terminal_point_from_alacritty(*range.start()),
            end: terminal_point_from_alacritty(*range.end()),
        }
    }
}

fn terminal_selection_range_from_alacritty(range: AlacSelectionRange) -> SelectionRange {
    SelectionRange {
        start: terminal_point_from_alacritty(range.start),
        end: terminal_point_from_alacritty(range.end),
        is_block: range.is_block,
    }
}

pub(super) fn clear_saved_screen(term: &mut Term<ZedListener>) {
    term.clear_screen(ClearMode::Saved);

    let cursor = term.grid().cursor.point;

    term.grid_mut().reset_region(..cursor.line);

    let line = term.grid()[cursor.line][..Column(term.grid().columns())]
        .iter()
        .cloned()
        .enumerate()
        .collect::<Vec<(usize, AlacCell)>>();

    for (index, cell) in line {
        term.grid_mut()[Line(0)][Column(index)] = cell;
    }

    term.grid_mut().cursor.point = AlacPoint::new(Line(0), term.grid_mut().cursor.point.column);
    let new_cursor = term.grid().cursor.point;

    if (new_cursor.line.0 as usize) < term.screen_lines() - 1 {
        term.grid_mut().reset_region((new_cursor.line + 1)..);
    }
}

pub(super) fn shrink_to_used(term: &mut Term<ZedListener>) {
    term.grid_mut().truncate();
}

pub(super) fn used_lines(term: &Term<ZedListener>) -> usize {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return term.total_lines();
    }
    let grid = term.grid();
    let cursor_line = grid.cursor.point.line.0.max(0) as usize;
    let last_occupied_line = (cursor_line + 1..term.screen_lines())
        .rev()
        .find(|&line| !grid[Line(line as i32)].is_clear())
        .unwrap_or(cursor_line);
    term.history_size() + last_occupied_line + 1
}

fn adjusted_last_hovered_word(
    grid: &Grid<AlacCell>,
    last_content: &Content,
) -> (Option<HoveredWord>, GridLinesChange) {
    let grid_size_changed =
        grid.columns() != last_content.columns || grid.screen_lines() != last_content.screen_lines;

    let Some(total_lines_delta) = grid
        .total_lines()
        .checked_signed_diff(last_content.total_lines)
    else {
        return (None, GridLinesChange::Unchanged);
    };

    let Some(display_offset_delta) = grid
        .display_offset()
        .checked_signed_diff(last_content.display_offset)
    else {
        return (None, GridLinesChange::Unchanged);
    };

    let grid_visible_lines_changed = total_lines_delta != display_offset_delta;

    let grid_lines_change = if grid_size_changed || grid_visible_lines_changed {
        GridLinesChange::Changed
    } else {
        GridLinesChange::Unchanged
    };

    let hovered_word = if let Some(last_hovered_word) = last_content.last_hovered_word.as_ref()
        && grid_lines_change == GridLinesChange::Unchanged
    {
        if total_lines_delta == 0 {
            // Viewport and content are the same, we can reuse existing match
            Some(last_hovered_word.clone())
        } else {
            // Content is changed, but viewport is shifted the same, reuse
            // the match, but need to shift the match lines by the same amount.
            let mut adjusted_hovered_word = last_hovered_word.clone();
            adjusted_hovered_word.word_match = Range::new(
                Point::new(
                    last_hovered_word.word_match.start().line - display_offset_delta as i32,
                    last_hovered_word.word_match.start().column,
                ),
                Point::new(
                    last_hovered_word.word_match.end().line - display_offset_delta as i32,
                    last_hovered_word.word_match.end().column,
                ),
            );

            Some(adjusted_hovered_word)
        }
    } else {
        None
    };

    (hovered_word, grid_lines_change)
}

pub(super) fn make_content(term: &Term<ZedListener>, last_content: &Content) -> Content {
    let content = term.renderable_content();

    let estimated_size = content.display_iter.size_hint().0;
    let mut cells = Vec::with_capacity(estimated_size);

    cells.extend(content.display_iter.map(|ic| IndexedCell {
        point: terminal_point_from_alacritty(ic.point),
        cell: terminal_cell_from_alacritty(ic.cell),
    }));

    let grid = term.grid();
    let (last_hovered_word, grid_lines_change) = adjusted_last_hovered_word(grid, last_content);

    let bottom_line = term.screen_lines() as i32 - 1 - content.display_offset as i32;
    let bottom_row_occupied = content.cursor.point.line.0 >= bottom_line
        || cells
            .iter()
            .rev()
            .take_while(|cell| cell.point.line >= bottom_line)
            .any(|cell| cell.cell.character() != ' ');

    Content {
        cells,
        mode: terminal_modes_from_alacritty(content.mode),
        total_lines: grid.total_lines(),
        display_offset: grid.display_offset(),
        columns: grid.columns(),
        screen_lines: grid.screen_lines(),
        selection_text: Default::default(),
        selection: content
            .selection
            .map(terminal_selection_range_from_alacritty),
        cursor: Cursor::from_alacritty(content.cursor),
        cursor_char: term.grid()[content.cursor.point].c,
        terminal_bounds: last_content.terminal_bounds,
        last_hovered_word,
        grid_lines_change,
        scrolled_to_top: content.display_offset == term.history_size(),
        scrolled_to_bottom: content.display_offset == 0,
        bottom_row_occupied,
    }
}

pub(super) fn content_text(term: &Term<ZedListener>) -> String {
    let start = AlacPoint::new(term.topmost_line(), Column(0));
    let end = AlacPoint::new(term.bottommost_line(), term.last_column());
    term.bounds_to_string(start, end)
}

/// Full grid text with soft-wrapped rows joined back into their logical line.
///
/// `content_text` terminates every physical row, which turns one long line into
/// one line per screen row and makes `head_lines: 1` depend on the window width.
pub(super) fn content_text_logical(term: &Term<ZedListener>) -> String {
    let start = AlacPoint::new(term.topmost_line(), Column(0));
    let end = AlacPoint::new(term.bottommost_line(), term.last_column());
    // `bounds_to_string` sets `include_wrapped_wide` only for the final row, so the
    // topmost row never reads a non-existent previous line (an Alacritty bug we
    // would hit if every row were converted individually).
    let mut text = term.bounds_to_string(start, end);
    while text.ends_with("\n\n") {
        text.pop();
    }
    text.strip_suffix('\n').map(str::to_owned).unwrap_or(text)
}

/// Splits already-decoded text into the capture's head/tail windows, so that
/// the grid can serve as the capture source while it still holds every line.
pub(super) fn capture_from_text(text: String) -> CapturedOutput {
    let mut capture = CaptureText::default();
    capture.append(&text);
    capture.into_output()
}

pub(super) fn total_lines(term: &Term<ZedListener>) -> usize {
    term.total_lines()
}

pub(super) fn screen_lines(term: &Term<ZedListener>) -> usize {
    term.screen_lines()
}

pub(super) fn full_content_range(term: &Term<ZedListener>) -> Range {
    let start = AlacPoint::new(term.topmost_line(), Column(0));
    let end = AlacPoint::new(term.bottommost_line(), term.last_column());
    Range::from_alacritty(start..=end)
}

pub(super) fn last_non_empty_lines(term: &Term<ZedListener>, line_count: usize) -> Vec<String> {
    let grid = term.grid();
    let mut lines = Vec::new();

    let mut current_line = grid.bottommost_line().0;
    let topmost_line = grid.topmost_line().0;

    while current_line >= topmost_line && lines.len() < line_count {
        let (logical_line_start, logical_line) =
            logical_line_for_row(grid, current_line, topmost_line);

        if let Some(line) = process_line(logical_line) {
            lines.push(line);
        }

        current_line = logical_line_start - 1;
    }

    lines.reverse();
    lines
}

pub(super) fn update_vi_cursor_for_scroll(term: &mut Term<ZedListener>, scroll: Scroll) {
    match scroll {
        Scroll::Delta(delta) => {
            term.vi_mode_cursor = term.vi_mode_cursor.scroll(term, delta);
        }
        Scroll::PageUp => {
            let lines = term.screen_lines() as i32;
            term.vi_mode_cursor = term.vi_mode_cursor.scroll(term, lines);
        }
        Scroll::PageDown => {
            let lines = -(term.screen_lines() as i32);
            term.vi_mode_cursor = term.vi_mode_cursor.scroll(term, lines);
        }
        Scroll::Top => {
            let point = AlacPoint::new(term.topmost_line(), Column(0));
            term.vi_mode_cursor = ViModeCursor::new(point);
        }
        Scroll::Bottom => {
            let point = AlacPoint::new(term.bottommost_line(), Column(0));
            term.vi_mode_cursor = ViModeCursor::new(point);
        }
    }
}

pub(super) fn update_selection_to_vi_cursor(term: &mut Term<ZedListener>) -> Option<Point> {
    let mut selection = term.selection.take()?;
    let point = term.vi_mode_cursor.point;
    selection.update(point, AlacDirection::Right);
    term.selection = Some(selection);
    Some(terminal_point_from_alacritty(point))
}

pub(super) fn find_from_terminal_point(
    term: &AlacrittyTerm,
    point: Point,
    regex_searches: &mut RegexSearches,
    path_style: PathStyle,
) -> Option<HyperlinkMatch> {
    let point = point.to_alacritty().grid_clamp(term, Boundary::Grid);
    hyperlinks::find_from_grid_point(term, point, regex_searches, path_style)
}

fn logical_line_for_row(grid: &Grid<AlacCell>, current: i32, topmost: i32) -> (i32, String) {
    let start = find_logical_line_start(grid, current, topmost);
    let mut line = String::new();
    for row in start..=current {
        line.push_str(&row_to_string(&grid[Line(row)]));
    }
    (start, line)
}

fn find_logical_line_start(grid: &Grid<AlacCell>, current: i32, topmost: i32) -> i32 {
    let mut line_start = current;
    while line_start > topmost {
        let previous_line = Line(line_start - 1);
        let last_cell = &grid[previous_line][Column(grid.columns() - 1)];
        if !last_cell.flags.contains(Flags::WRAPLINE) {
            break;
        }
        line_start -= 1;
    }
    line_start
}

fn row_to_string(row: &Row<AlacCell>) -> String {
    row[..Column(row.len())]
        .iter()
        .map(|cell| cell.c)
        .collect::<String>()
}

fn process_line(line: String) -> Option<String> {
    let trimmed = line.trim_end().to_string();
    if !trimmed.is_empty() {
        Some(trimmed)
    } else {
        None
    }
}

/// Appends a stringified task summary to the terminal, after its output.
///
/// SAFETY: This function should only be called after terminal's PTY is no longer alive.
/// New text being added to the terminal here, uses "less public" APIs,
/// which are not maintaining the entire terminal state intact.
///
///
/// The library
///
/// * does not increment inner grid cursor's _lines_ on `input` calls
///   (but displaying the lines correctly and incrementing cursor's columns)
///
/// * ignores `\n` and \r` character input, requiring the `newline` call instead
///
/// * does not alter grid state after `newline` call
///   so its `bottommost_line` is always the same additions, and
///   the cursor's `point` is not updated to the new line and column values
///
/// * ??? there could be more consequences, and any further "proper" streaming from the PTY might bug and/or panic.
///   Still, subsequent `append_text_to_term` invocations are possible and display the contents correctly.
///
/// Despite the quirks, this is the simplest approach to appending text to the terminal: its alternative, `grid_mut` manipulations,
/// do not properly set the scrolling state and display odd text after appending; also those manipulations are more tedious and error-prone.
/// The function achieves proper display and scrolling capabilities, at a cost of grid state not properly synchronized.
/// This is enough for printing moderately-sized texts like task summaries, but might break or perform poorly for larger texts.
pub(super) unsafe fn append_text_to_term(term: &mut Term<ZedListener>, text_lines: &[&str]) {
    term.newline();
    term.grid_mut().cursor.point.column = Column(0);
    for line in text_lines {
        for character in line.chars() {
            term.input(character);
        }
        term.newline();
        term.grid_mut().cursor.point.column = Column(0);
    }
}

pub(super) fn search_matches(term: &AlacrittyTerm, searcher: Search) -> Vec<Range> {
    let mut searcher = searcher.into_alacritty();
    all_search_matches(term, &mut searcher)
        .map(Range::from_alacritty)
        .collect()
}

fn all_search_matches<'a, T>(
    term: &'a Term<T>,
    regex: &'a mut RegexSearch,
) -> impl Iterator<Item = Match> + 'a {
    let start = AlacPoint::new(term.grid().topmost_line(), Column(0));
    let end = AlacPoint::new(term.grid().bottommost_line(), term.grid().last_column());
    RegexIter::new(start, end, AlacDirection::Right, term, regex)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn terminal_hyperlink_from_alacritty_keeps_alacritty_storage() {
        let hyperlink = AlacHyperlink::new(Some("id"), "https://example.com".to_string());
        let hyperlink = terminal_hyperlink_from_alacritty(hyperlink);

        assert!(matches!(&hyperlink.data, HyperlinkData::Alacritty(_)));
        assert_eq!(hyperlink.id(), Some("id"));
        assert_eq!(hyperlink.uri(), "https://example.com");
    }

    #[test]
    fn terminal_cell_from_alacritty_shares_extra_storage() {
        let mut cell = AlacCell::default();
        cell.push_zerowidth('a');

        let converted = terminal_cell_from_alacritty(&cell);

        match (&cell.extra, &converted.cell.extra) {
            (Some(extra), Some(converted_extra)) => assert!(Arc::ptr_eq(extra, converted_extra)),
            _ => panic!("expected extra storage on both cells"),
        }
    }

    #[test]
    fn terminal_modes_round_trip_alacritty_flags() {
        let alacritty_modes = TermMode::APP_CURSOR
            | TermMode::BRACKETED_PASTE
            | TermMode::ALT_SCREEN
            | TermMode::MOUSE_DRAG
            | TermMode::SGR_MOUSE
            | TermMode::VI;

        let terminal_modes = terminal_modes_from_alacritty(alacritty_modes);
        assert!(terminal_modes.contains(Modes::APP_CURSOR));
        assert!(terminal_modes.contains(Modes::BRACKETED_PASTE));
        assert!(terminal_modes.contains(Modes::ALT_SCREEN));
        assert!(terminal_modes.contains(Modes::MOUSE_DRAG));
        assert!(terminal_modes.intersects(Modes::MOUSE_MODE));
        assert!(terminal_modes.contains(Modes::SGR_MOUSE));
        assert!(terminal_modes.contains(Modes::VI));
        assert!(!terminal_modes.contains(Modes::MOUSE_REPORT_CLICK));

        let alacritty_modes = terminal_modes.to_alacritty();
        assert!(alacritty_modes.contains(TermMode::APP_CURSOR));
        assert!(alacritty_modes.contains(TermMode::BRACKETED_PASTE));
        assert!(alacritty_modes.contains(TermMode::ALT_SCREEN));
        assert!(alacritty_modes.contains(TermMode::MOUSE_DRAG));
        assert!(alacritty_modes.contains(TermMode::SGR_MOUSE));
        assert!(alacritty_modes.contains(TermMode::VI));
        assert!(!alacritty_modes.contains(TermMode::MOUSE_REPORT_CLICK));
    }

    #[test]
    fn terminal_selection_range_round_trip_alacritty_range() {
        let alacritty_range = AlacSelectionRange {
            start: AlacPoint::new(Line(-2), Column(3)),
            end: AlacPoint::new(Line(4), Column(8)),
            is_block: true,
        };

        let terminal_range = terminal_selection_range_from_alacritty(alacritty_range);
        assert_eq!(
            terminal_range,
            SelectionRange {
                start: Point {
                    line: -2,
                    column: 3
                },
                end: Point { line: 4, column: 8 },
                is_block: true,
            }
        );
    }

    #[test]
    fn capture_keeps_pipes_from_corrupting_each_other() {
        let capture = SharedCapture::new();
        capture.feed(CaptureStream::Stdout, b"\x1b[");
        capture.feed(CaptureStream::Stderr, b"ERROR\n");
        capture.feed(CaptureStream::Stdout, b"31mOK\x1b[0m\n");
        assert_eq!(capture.snapshot().full_text(), "ERROR\nOK\n");
    }

    #[test]
    fn closing_stderr_does_not_flush_stdout_sync_window() {
        let capture = SharedCapture::new();
        capture.feed(CaptureStream::Stdout, b"\x1b[?2026hCOMPLETE");
        capture.stop_sync(CaptureStream::Stderr);
        assert_eq!(capture.snapshot().full_text(), "");
        capture.stop_sync(CaptureStream::Stdout);
        assert_eq!(capture.snapshot().full_text(), "COMPLETE");
    }

    fn capture_of(chunks: &[&[u8]]) -> CapturedOutput {
        let capture = SharedCapture::new();
        for chunk in chunks {
            capture.feed(CaptureStream::Stdout, chunk);
        }
        capture.snapshot()
    }

    #[test]
    fn capture_preserves_unicode_and_blank_lines() {
        let captured = capture_of(&["A\u{00a0}\n\nB".as_bytes()]);
        assert_eq!(captured.full_text(), "A\u{00a0}\n\nB");
        assert!(!captured.middle_omitted);
    }

    #[test]
    fn capture_preserves_cjk_split_across_chunks() {
        let captured = capture_of(&[b"a", "\u{754c}".as_bytes(), b"rest"]);
        assert_eq!(captured.full_text(), "a\u{754c}rest");
    }

    #[test]
    fn capture_reset_drops_previous_output() {
        let captured = capture_of(&[b"A", b"\x1bc", b"AFTER"]);
        assert_eq!(captured.full_text(), "AFTER");
        assert!(!captured.middle_omitted);
    }

    #[test]
    fn capture_reset_drops_text_already_flushed_to_the_capture() {
        let captured = capture_of(&[b"OLD\n", b"\x1bc", b"NEW\n"]);
        assert_eq!(captured.full_text(), "NEW\n");
    }

    #[test]
    fn capture_retains_early_line_in_long_stream() {
        let mut stream = String::new();
        for index in 1..=16_000 {
            if index == 10_001 {
                stream.push_str("marker\n");
            } else {
                stream.push_str(&format!("x{index}\n"));
            }
        }
        let captured = capture_of(&[stream.as_bytes()]);
        assert!(
            captured.full_text().lines().any(|line| line == "marker"),
            "a line near the start must survive far more output than the grid keeps"
        );
    }

    #[test]
    fn capture_keeps_valid_prefix_of_oversized_first_line() {
        let line = "x".repeat(300 * 1024);
        let captured = capture_of(&[line.as_bytes()]);
        assert!(
            !captured.head.is_empty(),
            "a 300 KiB first line must still expose a head prefix"
        );
        assert!(captured.head.len() <= CAPTURE_HEAD_BYTES);
        assert!(captured.head.chars().all(|character| character == 'x'));
        assert!(!captured.middle_omitted, "300 KiB fits in head plus tail");
    }

    #[test]
    fn capture_head_stays_closed_when_the_tail_starts_mid_character() {
        // Keep the head closed once the tail opens, or `full_text` interleaves
        // head bytes after the tail's first byte.
        let filler = "x".repeat(CAPTURE_HEAD_BYTES - 1);
        let captured = capture_of(&[filler.as_bytes(), "界".as_bytes(), b"after\n"]);

        assert_eq!(captured.head, filler);
        assert!(
            captured.tail.starts_with('界'),
            "the character that did not fit opens the tail: {:?}",
            &captured.tail[..captured.tail.len().min(16)]
        );
        assert_eq!(captured.full_text(), format!("{filler}界after\n"));
    }

    #[test]
    fn capture_head_stops_growing_once_tail_starts() {
        let stream = format!(
            "{}a\n{}",
            "x".repeat(CAPTURE_HEAD_BYTES - 1),
            "y".repeat(CAPTURE_HEAD_BYTES),
        );
        let captured = capture_of(&[stream.as_bytes()]);

        assert_eq!(captured.head.len(), CAPTURE_HEAD_BYTES);
        assert!(captured.head.ends_with('a'), "head must stop at the seam");
        assert!(
            !captured.head.ends_with("a\n"),
            "the newline belongs to the tail once the head is full"
        );
        assert!(stream.starts_with(&captured.head));
        assert!(stream.ends_with(&captured.tail));
        assert!(!captured.middle_omitted, "600 KiB fits in head plus tail");
        assert_eq!(
            captured.head.len() + captured.tail.len(),
            stream.len(),
            "head and tail must partition the stream without overlap"
        );
        assert_eq!(captured.full_text(), stream);
    }

    #[test]
    fn capture_drops_parsers_without_losing_text() {
        let capture = SharedCapture::new();
        assert!(!capture.parsers_resident());
        capture.feed(CaptureStream::Stdout, b"before");
        assert!(capture.parsers_resident());

        capture.drop_parsers();
        assert!(
            !capture.parsers_resident(),
            "dropping parsers must free the per-stream reservations"
        );
        assert_eq!(capture.snapshot().full_text(), "before");

        capture.feed(CaptureStream::Stdout, b" after");
        assert!(
            capture.parsers_resident(),
            "a later feed must recreate the parser"
        );
        assert_eq!(capture.snapshot().full_text(), "before after");
    }

    #[test]
    fn capture_keeps_enough_tail_for_large_tail_lines_selection() {
        let mut stream = String::new();
        for index in 1..=200_000 {
            stream.push_str(&format!("{index}\n"));
        }
        let captured = capture_of(&[stream.as_bytes()]);

        assert!(captured.middle_omitted, "100k lines exceed head and tail");
        let tail_lines: Vec<&str> = captured.tail.lines().collect();
        assert!(
            tail_lines.len() >= 20_000,
            "tail_lines: 20000 must be servable from the retained tail, got {} lines",
            tail_lines.len()
        );
        assert_eq!(tail_lines.last(), Some(&"200000"));
        assert!(!captured.full_text().contains('\u{2026}'));
    }

    #[test]
    fn capture_keeps_tab_characters() {
        let captured = capture_of(&[&b"a\tb\n"[..]]);
        assert_eq!(captured.full_text(), "a\tb\n");
    }

    #[test]
    fn capture_overwrites_after_backspace() {
        let captured = capture_of(&[&b"abc\x08\x08B\n"[..]]);
        assert_eq!(captured.full_text(), "aBc\n");
    }

    #[test]
    fn capture_clear_line_erases_from_the_cursor() {
        let captured = capture_of(&[&b"hello\x08\x08\x1b[K\n"[..]]);
        assert_eq!(captured.full_text(), "hel\n");

        // EL1 clears up to the cursor, leaving the columns after it intact.
        let captured = capture_of(&[&b"hello\x08\x08\x1b[1KZ\n"[..]]);
        assert_eq!(captured.full_text(), "   Zo\n");

        // EL2 clears the line but leaves the cursor, so `world` keeps its columns.
        let captured = capture_of(&[&b"hello\x1b[2Kworld\n"[..]]);
        assert_eq!(captured.full_text(), "     world\n");
    }

    #[test]
    fn semantic_selection_stops_at_tree_branch() {
        let config = pty_term_config(1000, SettingsCursorShape::default());
        let (events_tx, _events_rx) = futures::channel::mpsc::unbounded();
        let mut term = Term::new(
            config,
            &TerminalBounds::default(),
            ZedListener {
                sender: events_tx,
                generation: 0,
            },
        );
        for character in "└─zms-demo.target".chars() {
            term.input(character);
        }

        let selection = Selection::new(
            SelectionType::Semantic,
            Point::new(0, 2),
            SelectionSide::Left,
        );
        set_selection(&mut term, Some(&selection));

        assert_eq!(selection_text(&term).as_deref(), Some("zms-demo.target"));
    }
}
