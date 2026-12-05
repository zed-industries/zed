use std::{
    cell::{OnceCell, RefCell},
    future::Future,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
pub use bench_metrics::{BenchMeasurement, CountingAllocator, MetricReport};
use hdrhistogram::Histogram;

use crate::{
    AnyView, AnyWindowHandle, App, AppCell, AppContext, AssetSource, BackgroundExecutor, Bounds,
    Context, Empty, Entity, EntityId, Focusable, ForegroundExecutor, Global, GpuStats,
    GpuStatsUnsupported, Pixels, Platform, PlatformHeadlessRenderer, PlatformTextSystem, Render,
    Reservation, Size, SvgRenderer, Task, TestPlatform, ThreadedDispatcher, VisualContext, Window,
    WindowBounds, WindowHandle, WindowOptions,
    app::GpuiBorrow,
    profiler::{
        self, FrameEvent, FrameTimingCollector,
        journal::{ForegroundEvent, ForegroundJournalCollector, ForegroundJournalEntry},
    },
};

/// Returns a benchmark platform backed by this thread's shared dispatcher.
///
/// The platform uses this thread's shared multithreaded [`ThreadedDispatcher`], so
/// background work runs with production concurrency in real time. The dispatcher
/// is cached per thread and reused across benchmark invocations so worker and
/// timer threads persist for the whole process instead of being recreated for
/// every Criterion calibration pass.
///
/// Text is shaped with the provided platform text system. Benchmarks generated
/// by `#[gpui::bench]` use the current platform's text system, so text-heavy
/// benchmark measurements include production shaping and glyph rasterization.
///
/// `headless_renderer_factory` supplies a renderer for benchmark windows, e.g.
/// `gpui_platform::current_headless_renderer`. When present, scenes drawn by
/// benchmarks are rasterized through the real sprite atlas and submitted to
/// the GPU on present, so quad/sprite regressions show up in measurements.
/// When `None`, presenting discards the scene. Currently only macOS provides
/// a headless renderer (Metal), so GPU submission is excluded from benchmark
/// measurements on other platforms.
pub fn bench_platform(
    headless_renderer_factory: Option<
        Box<dyn Fn() -> anyhow::Result<Option<Box<dyn PlatformHeadlessRenderer>>>>,
    >,
    text_system: Arc<dyn PlatformTextSystem>,
) -> Rc<dyn Platform> {
    thread_local! {
        static DISPATCHER: OnceCell<Arc<ThreadedDispatcher>> = const { OnceCell::new() };
    }
    let dispatcher = DISPATCHER.with(|cell| {
        cell.get_or_init(|| Arc::new(ThreadedDispatcher::new()))
            .clone()
    });
    let background_executor = BackgroundExecutor::new(dispatcher.clone());
    let foreground_executor = ForegroundExecutor::new(dispatcher);
    TestPlatform::with_platform(
        background_executor,
        foreground_executor,
        text_system,
        headless_renderer_factory,
    ) as Rc<dyn Platform>
}

/// Default target frame rate when a benchmark doesn't specify `fps = N`.
const DEFAULT_FPS: u64 = 120;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// Aggregate statistics for total foreground executor work observed during a
/// measured interval, returned by [`BenchReport::foreground_work`].
#[derive(Clone, Copy, Debug)]
pub struct ForegroundWorkSummary {
    /// Number of foreground work items recorded: task polls, action
    /// handlers, input dispatches, and folded sub-floor poll flushes.
    pub count: u64,
    /// Sum of every recorded item's duration.
    pub total: Duration,
    /// The longest single recorded item.
    pub max: Duration,
    /// 50th percentile duration.
    pub p50: Duration,
    /// 90th percentile duration.
    pub p90: Duration,
    /// 95th percentile duration.
    pub p95: Duration,
    /// 99th percentile duration.
    pub p99: Duration,
    /// How many whole frame budgets (at the report's configured FPS) were
    /// exceeded in total, summed across every recorded item.
    pub frame_budget_overruns_total: u64,
    /// How many whole frame budgets the longest recorded item exceeded.
    pub frame_budget_overruns_max: u64,
}

/// A small report produced by GPUI benchmarks.
#[derive(Clone)]
pub struct BenchReport {
    frame_snapshot: Rc<RefCell<WindowFrameSnapshot>>,
    metrics: MetricReport,
    frame_budget_nanos: u128,
}

impl Default for BenchReport {
    fn default() -> Self {
        Self::with_fps(DEFAULT_FPS)
    }
}

impl BenchReport {
    /// Creates a report whose per-frame budget is one frame at `fps` when
    /// counting frame budget overruns.
    pub fn with_fps(fps: u64) -> Self {
        assert!(fps > 0, "frame rate must be greater than zero");
        Self::with_frame_budget_nanos(NANOS_PER_SECOND / fps as u128)
    }

    /// Creates a report that treats `frame_budget_nanos` as the per-frame budget
    /// when counting frame budget overruns.
    pub fn with_frame_budget_nanos(frame_budget_nanos: u128) -> Self {
        assert!(
            frame_budget_nanos > 0,
            "frame budget must be at least one nanosecond"
        );
        Self {
            frame_snapshot: Rc::new(RefCell::new(WindowFrameSnapshot::new())),
            metrics: MetricReport::new(),
            frame_budget_nanos,
        }
    }

    /// Returns the per-iteration secondary metrics (retired instructions,
    /// cycles, context switches, ...) recorded alongside Criterion's primary
    /// measurement.
    pub fn metrics(&self) -> &MetricReport {
        &self.metrics
    }

    fn record_gpu_stats(&self, stats: GpuStats) {
        let mut snapshot = self.frame_snapshot.borrow_mut();
        // `.ok()` on `record`: this operation is infallible (the histogram auto-resizes).
        for frame_time in stats.frame_times {
            snapshot
                .gpu_frame_time
                .record(frame_time.as_nanos() as u64)
                .ok();
        }
        for invocations in stats.vertex_shader_invocations {
            snapshot.gpu_vertex_invocations.record(invocations);
        }
        for invocations in stats.fragment_shader_invocations {
            snapshot.gpu_fragment_invocations.record(invocations);
        }
    }

    fn record_frame_timings<'i>(&self, events: impl IntoIterator<Item = &'i FrameEvent>) {
        let mut snapshot = self.frame_snapshot.borrow_mut();
        // `.ok()` on `record`: this operation is infallible (the histograms auto-resize).
        for event in events {
            match event {
                FrameEvent::Draw(timing) => {
                    snapshot
                        .draw
                        .record(timing.draw_duration().as_nanos() as u64)
                        .ok();
                    if let Some(dirty_to_draw) = timing.dirty_to_draw_duration() {
                        snapshot
                            .dirty_to_draw
                            .record(dirty_to_draw.as_nanos() as u64)
                            .ok();
                    }
                    if timing.invalidations > 0 {
                        snapshot
                            .invalidations_per_frame
                            .record(timing.invalidations)
                            .ok();
                    }
                }
                FrameEvent::Present(timing) => {
                    if let Some(animation_interval) = timing.animation_interval {
                        snapshot
                            .present_interval
                            .record(animation_interval.as_nanos() as u64)
                            .ok();
                    }
                }
            }
        }
    }

    /// Records total foreground executor work observed during a measured
    /// interval: task polls, action handlers, and input dispatches, whether
    /// or not they produced a window draw. Draws and presents are excluded
    /// here since [`Self::record_frame_timings`] already accounts for them.
    fn record_foreground_events<'i>(&self, events: impl IntoIterator<Item = &'i ForegroundEvent>) {
        let mut snapshot = self.frame_snapshot.borrow_mut();
        for event in events {
            let duration = match event {
                ForegroundEvent::Draw(_) | ForegroundEvent::Present(_) => continue,
                // A flush's span (used by `ForegroundEvent::duration`) is not
                // the time spent polling; its summary total is.
                ForegroundEvent::SmallPolls(flush) => flush.summary.total,
                _ => event.duration(),
            };
            snapshot.foreground_work.record(duration);
        }
    }

    fn total_budget_overruns(&self, histogram: &Histogram<u64>) -> u64 {
        histogram
            .iter_recorded()
            .map(|value| {
                self.budget_overruns(Duration::from_nanos(value.value_iterated_to()))
                    * value.count_at_value()
            })
            .sum()
    }

    /// Returns how many whole frame budgets `foreground_time` exceeded the
    /// per frame budget by. This is a synthetic proxy for missed frames: the
    /// benchmark harness has no vsync, so it counts how many frame deadlines
    /// would have elapsed while the foreground thread was busy.
    fn budget_overruns(&self, foreground_time: Duration) -> u64 {
        let foreground_nanos = foreground_time.as_nanos();
        if foreground_nanos <= self.frame_budget_nanos {
            return 0;
        }

        let over_budget_nanos = foreground_nanos - self.frame_budget_nanos;
        over_budget_nanos.div_ceil(self.frame_budget_nanos) as u64
    }

    /// Returns aggregate statistics for total foreground executor work
    /// observed during the measured interval: every task poll, action
    /// handler, and input dispatch on the foreground thread, whether or not
    /// it produced a window draw. This is captured through GPUI's foreground
    /// journal, so it requires no window and surfaces a slow or stalled task
    /// even when nothing was drawn while it ran.
    ///
    /// Returns `None` when no foreground work was recorded, e.g. a
    /// [`BenchAppContext::bench_iter`] measurement that does no async work.
    pub fn foreground_work(&self) -> Option<ForegroundWorkSummary> {
        let frame_snapshot = self.frame_snapshot.borrow();
        let foreground_work = &frame_snapshot.foreground_work;
        if foreground_work.histogram.is_empty() {
            return None;
        }

        let max = Duration::from_nanos(foreground_work.histogram.max());
        Some(ForegroundWorkSummary {
            count: foreground_work.histogram.len(),
            total: Duration::from_nanos(foreground_work.total_nanos),
            max,
            p50: Duration::from_nanos(foreground_work.histogram.value_at_quantile(0.50)),
            p90: Duration::from_nanos(foreground_work.histogram.value_at_quantile(0.90)),
            p95: Duration::from_nanos(foreground_work.histogram.value_at_quantile(0.95)),
            p99: Duration::from_nanos(foreground_work.histogram.value_at_quantile(0.99)),
            frame_budget_overruns_total: self.total_budget_overruns(&foreground_work.histogram),
            frame_budget_overruns_max: self.budget_overruns(max),
        })
    }

    /// Prints this report to stderr.
    pub fn print(&self, benchmark_name: &str) {
        let frame_snapshot = self.frame_snapshot.borrow();
        if frame_snapshot.is_empty() && self.metrics.is_empty() {
            return;
        }

        eprintln!("GPUI bench report (all observed iterations): {benchmark_name}");
        eprintln!("  note: includes Criterion warmup/calibration");
        self.metrics.print("  ");
        self.print_histogram("window dirty-to-draw", &frame_snapshot.dirty_to_draw);
        self.print_histogram("window draw", &frame_snapshot.draw);
        self.print_histogram("window present interval", &frame_snapshot.present_interval);
        self.print_histogram("GPU frame time", &frame_snapshot.gpu_frame_time);
        for (name, counts) in [
            (
                "GPU vertex shader invocations",
                &frame_snapshot.gpu_vertex_invocations,
            ),
            (
                "GPU fragment shader invocations",
                &frame_snapshot.gpu_fragment_invocations,
            ),
        ] {
            if let Some(mean) = counts.mean() {
                eprintln!(
                    "  {name} per frame: mean {mean:.1}, min {}, max {}",
                    counts.min, counts.max
                );
            }
        }
        if !frame_snapshot.invalidations_per_frame.is_empty() {
            eprintln!(
                "  invalidations per frame: mean {:.2}, max {}",
                frame_snapshot.invalidations_per_frame.mean(),
                frame_snapshot.invalidations_per_frame.max()
            );
        }
        self.print_foreground_work(&frame_snapshot.foreground_work);
    }

    fn print_histogram(&self, name: &str, histogram: &Histogram<u64>) {
        if histogram.is_empty() {
            return;
        }

        eprintln!("  {name}:");
        self.print_histogram_body(histogram);
    }

    fn print_foreground_work(&self, foreground_work: &DurationHistogram) {
        if foreground_work.histogram.is_empty() {
            return;
        }

        eprintln!("  foreground executor work (task polls, actions, input dispatch):");
        eprintln!("    note: excludes window draw/present, reported separately above");
        eprintln!(
            "    total: {}",
            format_duration(Duration::from_nanos(foreground_work.total_nanos))
        );
        self.print_histogram_body(&foreground_work.histogram);
    }

    fn print_histogram_body(&self, histogram: &Histogram<u64>) {
        let max_foreground_time = Duration::from_nanos(histogram.max());
        eprintln!("    samples: {}", histogram.len());
        eprintln!(
            "    mean: {}",
            format_duration(Duration::from_nanos(histogram.mean() as u64))
        );
        eprintln!(
            "    p50: {}",
            format_duration(Duration::from_nanos(histogram.value_at_quantile(0.50)))
        );
        eprintln!(
            "    p90: {}",
            format_duration(Duration::from_nanos(histogram.value_at_quantile(0.90)))
        );
        eprintln!(
            "    p95: {}",
            format_duration(Duration::from_nanos(histogram.value_at_quantile(0.95)))
        );
        eprintln!(
            "    p99: {}",
            format_duration(Duration::from_nanos(histogram.value_at_quantile(0.99)))
        );
        eprintln!("    max: {}", format_duration(max_foreground_time));
        eprintln!(
            "    frame budget overruns total: {}",
            self.total_budget_overruns(histogram)
        );
        eprintln!(
            "    frame budget overruns max: {}",
            self.budget_overruns(max_foreground_time)
        );
    }
}

struct WindowFrameSnapshot {
    dirty_to_draw: Histogram<u64>,
    draw: Histogram<u64>,
    present_interval: Histogram<u64>,
    gpu_frame_time: Histogram<u64>,
    gpu_vertex_invocations: ExactCounts,
    gpu_fragment_invocations: ExactCounts,
    invalidations_per_frame: Histogram<u64>,
    foreground_work: DurationHistogram,
}

impl WindowFrameSnapshot {
    fn new() -> Self {
        Self {
            dirty_to_draw: Histogram::new(3).expect("3 significant digits is valid"),
            draw: Histogram::new(3).expect("3 significant digits is valid"),
            present_interval: Histogram::new(3).expect("3 significant digits is valid"),
            gpu_frame_time: Histogram::new(3).expect("3 significant digits is valid"),
            gpu_vertex_invocations: ExactCounts::default(),
            gpu_fragment_invocations: ExactCounts::default(),
            invalidations_per_frame: Histogram::new(3).expect("3 significant digits is valid"),
            foreground_work: DurationHistogram::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.dirty_to_draw.is_empty()
            && self.draw.is_empty()
            && self.present_interval.is_empty()
            && self.gpu_frame_time.is_empty()
            && self.gpu_vertex_invocations.samples == 0
            && self.gpu_fragment_invocations.samples == 0
            && self.foreground_work.histogram.is_empty()
    }
}

/// Exact statistics for deterministic per-frame counts, which a histogram's
/// bucketing (3 significant digits) would blur.
#[derive(Default)]
struct ExactCounts {
    total: u128,
    samples: u64,
    min: u64,
    max: u64,
}

impl ExactCounts {
    fn record(&mut self, count: u64) {
        self.min = if self.samples == 0 {
            count
        } else {
            self.min.min(count)
        };
        self.max = self.max.max(count);
        self.total += u128::from(count);
        self.samples += 1;
    }

    fn mean(&self) -> Option<f64> {
        (self.samples > 0).then(|| self.total as f64 / self.samples as f64)
    }
}

/// A duration histogram paired with an exact running total, since the
/// histogram's bucketed values (3 significant digits) approximate a sum less
/// precisely than tracking it directly.
struct DurationHistogram {
    histogram: Histogram<u64>,
    total_nanos: u64,
}

impl DurationHistogram {
    fn new() -> Self {
        Self {
            histogram: Histogram::new(3).expect("3 significant digits is valid"),
            total_nanos: 0,
        }
    }

    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos() as u64;
        // Infallible: the histogram auto-resizes.
        self.histogram.record(nanos).ok();
        self.total_nanos += nanos;
    }
}

fn format_duration(duration: Duration) -> String {
    format!("{:.3}ms", duration.as_secs_f64() * 1000.)
}

/// Enables profiler tracing for a measurement and collects its frame events
/// and foreground journal entries.
///
/// The previous tracing state is restored on drop, so a panicking measurement
/// doesn't leave tracing enabled for unrelated code such as a later benchmark
/// in the same process.
///
/// The foreground journal collector is created at the same point, so
/// foreground work recorded before the scope starts (e.g. per-iteration
/// setup) is excluded from what [`Self::finish`] returns: a collector only
/// observes entries recorded after its creation.
struct TraceScope {
    collector: FrameTimingCollector,
    journal_collector: ForegroundJournalCollector,
    _trace_guard: profiler::TraceGuard,
}

impl TraceScope {
    fn start(journal_collector: ForegroundJournalCollector) -> Self {
        let trace_guard = profiler::trace_scope();
        Self {
            collector: FrameTimingCollector::new(),
            journal_collector,
            _trace_guard: trace_guard,
        }
    }

    fn finish(mut self) -> TracedEvents {
        TracedEvents {
            frame_events: self.collector.collect_unseen(),
            journal_entries: self.journal_collector.collect_unseen().entries,
        }
    }
}

/// Events observed during one [`TraceScope`].
struct TracedEvents {
    frame_events: Vec<FrameEvent>,
    journal_entries: Vec<ForegroundJournalEntry>,
}

impl TracedEvents {
    /// Foreground journal entries that describe completed work (task polls,
    /// action handlers, input dispatches, draws, presents, and folded
    /// sub-floor polls), excluding interval boundaries and metadata.
    fn foreground_events(&self) -> impl Iterator<Item = &ForegroundEvent> {
        self.journal_entries.iter().filter_map(|entry| match entry {
            ForegroundJournalEntry::Event(event) => Some(event),
            _ => None,
        })
    }
}

struct MeasuredTaskInput<Input> {
    input: Input,
    trace_scope: Option<TraceScope>,
    app: Option<Rc<AppCell>>,
}

struct MeasuredTaskOutput<Output> {
    trace_scope: Option<TraceScope>,
    app: Option<Rc<AppCell>>,
    report: BenchReport,
    _output: Output,
}

impl<Output> Drop for MeasuredTaskOutput<Output> {
    fn drop(&mut self) {
        let trace_scope = self
            .trace_scope
            .take()
            .expect("measured task output should retain its trace scope");
        let events = trace_scope.finish();
        self.report.record_frame_timings(events.frame_events.iter());
        self.report
            .record_foreground_events(events.foreground_events());
        // Drain GPU stats before `_output` and `MeasuredTaskInput` drop so
        // benchmarks whose teardown closes a window still record its GPU work.
        if let Some(app) = self.app.take() {
            for stats in take_gpu_stats(&app) {
                self.report.record_gpu_stats(stats);
            }
        }
    }
}

/// Waits for GPU work submitted by every open window and returns each
/// window's GPU statistics for frames submitted since the last call. Windows
/// whose renderer can't measure GPU work are skipped.
fn take_gpu_stats(app: &AppCell) -> Vec<GpuStats> {
    let windows: Vec<_> = app
        .borrow_mut()
        .windows
        .values_mut()
        .filter_map(|window| window.as_deref_mut()?.platform_window.as_test().cloned())
        .collect();
    windows
        .iter()
        .filter_map(|window| match window.take_gpu_stats() {
            Ok(stats) => Some(stats),
            Err(error) if error.is::<GpuStatsUnsupported>() => None,
            Err(error) => panic!("failed to wait for benchmark GPU work: {error:#}"),
        })
        .collect()
}

#[cfg(test)]
fn run_task_to_completion<Output>(
    foreground_executor: &ForegroundExecutor,
    task: Task<Output>,
) -> Output
where
    Output: 'static,
{
    let output = Rc::new(RefCell::new(None));
    foreground_executor
        .spawn({
            let output = output.clone();
            async move {
                *output.borrow_mut() = Some(task.await);
            }
        })
        .detach();

    foreground_executor
        .dispatcher()
        .as_threaded()
        .expect("BenchAppContext requires a ThreadedDispatcher")
        .run_until(|| output.borrow_mut().take())
}

/// A GPUI app context for Criterion benchmarks.
///
/// `BenchAppContext` is intentionally separate from `TestAppContext`: it owns a
/// benchmark app instance and exposes only the app/window operations needed by
/// benchmark setup. Criterion remains responsible for the measured loop via its
/// `Bencher` API.
#[derive(Clone)]
pub struct BenchAppContext<'a, 'measurement> {
    app: Rc<AppCell>,
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    benchmark_name: Option<&'static str>,
    bencher: Rc<RefCell<Option<&'a mut criterion::Bencher<'measurement, BenchMeasurement>>>>,
    report: BenchReport,
}

impl<'a, 'measurement> BenchAppContext<'a, 'measurement> {
    /// Creates a new benchmark app context backed by the provided platform.
    ///
    /// The platform's executors must be backed by a [`ThreadedDispatcher`]
    /// (see [`bench_platform`]) so the context can drain foreground work via
    /// [`Self::run_until_idle`]; panics otherwise.
    pub fn new(
        platform: Rc<dyn Platform>,
        benchmark_name: Option<&'static str>,
        bencher: &'a mut criterion::Bencher<'measurement, BenchMeasurement>,
    ) -> Self {
        Self::build(platform, benchmark_name, bencher, BenchReport::default())
    }

    /// Creates a new benchmark app context backed by the provided platform.
    ///
    /// The platform's executors must be backed by a [`ThreadedDispatcher`]
    /// (see [`bench_platform`]) so the context can drain foreground work via
    /// [`Self::run_until_idle`]; panics otherwise.
    #[doc(hidden)]
    pub fn new_with_platform_and_report(
        platform: Rc<dyn Platform>,
        benchmark_name: Option<&'static str>,
        bencher: &'a mut criterion::Bencher<'measurement, BenchMeasurement>,
        report: BenchReport,
    ) -> Self {
        Self::build(platform, benchmark_name, bencher, report)
    }

    fn build(
        platform: Rc<dyn Platform>,
        benchmark_name: Option<&'static str>,
        bencher: &'a mut criterion::Bencher<'measurement, BenchMeasurement>,
        report: BenchReport,
    ) -> Self {
        let background_executor = platform.background_executor();
        // Validate up front so misconfiguration fails at construction with a
        // clear message instead of deep inside `run_until_idle`.
        assert!(
            background_executor.dispatcher().as_threaded().is_some(),
            "BenchAppContext requires a platform whose executors are backed by a \
             ThreadedDispatcher; construct one with gpui::bench_platform"
        );
        let foreground_executor = platform.foreground_executor();
        let asset_source = Arc::new(());
        // Benchmark setup must not make accidental network requests. The
        // production `BlockedHttpClient` reports them without enabling a
        // configurable test double through `test-support`.
        let http_client: Arc<dyn http_client::HttpClient> =
            Arc::new(http_client::BlockedHttpClient::new());
        let app = App::new_app(platform, asset_source, http_client);

        Self {
            app,
            background_executor,
            foreground_executor,
            benchmark_name,
            bencher: Rc::new(RefCell::new(Some(bencher))),
            report,
        }
    }

    /// The benchmark function name that created this context.
    pub fn benchmark_name(&self) -> Option<&'static str> {
        self.benchmark_name
    }

    /// Returns the background executor used by this benchmark app.
    pub fn background_executor(&self) -> &BackgroundExecutor {
        &self.background_executor
    }

    /// Returns the foreground executor used by this benchmark app.
    pub fn foreground_executor(&self) -> &ForegroundExecutor {
        &self.foreground_executor
    }

    /// Updates the app and flushes synchronous GPUI effects afterward.
    pub fn update<R>(&mut self, update: impl FnOnce(&mut App) -> R) -> R {
        let mut app = self.app.borrow_mut();
        app.update(update)
    }

    /// Reads app state.
    pub fn read<R>(&self, read: impl FnOnce(&App) -> R) -> R {
        let app = self.app.borrow();
        read(&app)
    }

    /// Replaces the app's asset source, as [`crate::Application::with_assets`] does,
    /// so benchmarks load assets such as SVG icons by path like production code.
    ///
    /// Call this during setup, before any window draws an asset.
    pub fn set_asset_source(&mut self, asset_source: impl AssetSource) {
        let asset_source: Arc<dyn AssetSource> = Arc::new(asset_source);
        let mut app = self.app.borrow_mut();
        app.svg_renderer = SvgRenderer::new(asset_source.clone());
        app.asset_source = asset_source;
    }

    /// Runs queued foreground tasks on this thread and waits for in flight
    /// background work to finish. Timers that aren't due yet are not waited
    /// for (see [`ThreadedDispatcher::run_until_idle`]). Scheduled frames are
    /// delivered after each task poll and when there are no ready tasks, but
    /// animations alone do not keep this method running.
    pub fn run_until_idle(&self) {
        let dispatcher = self
            .background_executor
            .dispatcher()
            .as_threaded()
            .expect("validated in BenchAppContext::build");
        dispatcher.run_until_idle_with(|| {
            let ran_tasks = dispatcher.run_ready_main_tasks_with(
                || true,
                || {
                    self.dispatch_pending_frames(|| true);
                },
            );
            if !ran_tasks {
                self.dispatch_pending_frames(|| true);
            }
            ran_tasks
        });
    }

    /// Alternates draining queued work with GPUI update cycles until neither
    /// makes progress, so state dropped by benchmark code is fully released.
    ///
    /// Dropped entities are released only inside an update's effect flush, and
    /// releases cascade: one flush drops the entities whose handles are gone,
    /// their drops release further handles and can queue foreground work, and
    /// a later flush collects those. Executor pumping alone never runs a
    /// flush, so without this dropped state would linger in the entity map
    /// until some woken task happened to run an update. Production gets this
    /// cadence for free from frames and input events.
    pub fn settle(&mut self) {
        let dispatcher = self.background_executor.dispatcher().clone();
        let dispatcher = dispatcher
            .as_threaded()
            .expect("validated in BenchAppContext::build");
        loop {
            self.run_until_idle();
            self.update(|_| ());
            self.dispatch_pending_frames(|| true);
            if dispatcher.is_idle() {
                return;
            }
        }
    }

    /// Runs main-thread tasks until `ready` returns a value.
    ///
    /// While incomplete, scheduled frames run after each task poll and while
    /// waiting for work. Readiness is checked before frame delivery, so completion
    /// does not wait for a final presentation; renderer sessions do that explicitly.
    pub fn run_until<R>(&self, ready: impl FnMut() -> Option<R>) -> R {
        self.background_executor
            .dispatcher()
            .as_threaded()
            .expect("validated in BenchAppContext::build")
            .run_until_with_frames(ready, || self.dispatch_pending_frames(|| true))
    }

    /// Creates a collector observing foreground journal entries recorded
    /// from this point on, for use by a new [`TraceScope`].
    fn foreground_journal_collector(&self) -> ForegroundJournalCollector {
        self.read(|app| app.foreground_journal().collector())
    }

    /// Measures a generic benchmark workload using Criterion's iteration loop.
    ///
    /// The closure is invoked once per Criterion iteration with this
    /// benchmark app context so it can update GPUI state. Each iteration then
    /// delivers the scheduled frame batch, without draining foreground tasks.
    ///
    /// Any window draws triggered by the workload are recorded into the
    /// benchmark's frame report through the GPUI frame profiler.
    pub fn bench_iter(&mut self, mut benchmark: impl FnMut(&mut Self)) {
        let bencher = self.take_bencher("bench_iter");
        self.dispatch_pending_frames(|| true);
        self.take_gpu_stats();
        let collector = TraceScope::start(self.foreground_journal_collector());
        self.report.metrics.discard_pending();
        let mut iterations = 0;
        let mut benchmark = || {
            iterations += 1;
            benchmark(self);
            self.dispatch_pending_frames(|| true);
        };
        bencher.iter(&mut benchmark);
        let events = collector.finish();
        self.report.metrics.record_sample(iterations);
        self.report.record_frame_timings(events.frame_events.iter());
        self.report
            .record_foreground_events(events.foreground_events());
        self.record_gpu_stats();
        self.replace_bencher(bencher);
    }

    /// Measures a GPUI task to completion using Criterion's iteration loop.
    ///
    /// The closure is invoked once per Criterion iteration. The returned task
    /// may depend on foreground work, background work, timers, or external
    /// workers that wake GPUI tasks. Its output is dropped after the timed
    /// interval.
    ///
    /// Any window draws triggered by the task are recorded into the benchmark's
    /// frame report through the GPUI frame profiler.
    pub fn bench_task<Output>(&mut self, mut benchmark: impl FnMut(&mut Self) -> Task<Output>)
    where
        Output: 'static,
    {
        self.bench_batched_task_internal("bench_task", |_| (), |_, cx| benchmark(cx));
    }

    /// Measures a GPUI task with per-iteration setup outside the timed interval.
    ///
    /// `setup` runs before timing starts. The returned input is passed by mutable
    /// reference to `benchmark`, which returns the task whose completion is
    /// measured. Both the setup input and task output are dropped after timing
    /// stops.
    ///
    /// Each iteration is kept in its own Criterion batch so profiler tracing and
    /// destruction cannot overlap adjacent measurements.
    pub fn bench_batched_task<Input, Output>(
        &mut self,
        setup: impl FnMut(&mut Self) -> Input,
        benchmark: impl FnMut(&mut Input, &mut Self) -> Task<Output>,
    ) where
        Output: 'static,
    {
        self.bench_batched_task_internal("bench_batched_task", setup, benchmark);
    }

    fn bench_batched_task_internal<Input, Output>(
        &mut self,
        benchmark_kind: &str,
        mut setup: impl FnMut(&mut Self) -> Input,
        mut benchmark: impl FnMut(&mut Input, &mut Self) -> Task<Output>,
    ) where
        Output: 'static,
    {
        let bencher = self.take_bencher(benchmark_kind);
        let mut setup_context = self.clone();
        let mut benchmark_context = self.clone();
        let foreground_executor = self.foreground_executor.clone();
        let report = self.report.clone();
        report.metrics.discard_pending();
        let iterations = std::cell::Cell::new(0);

        bencher.iter_batched_ref(
            || {
                // The previous iteration's input and output were just
                // dropped; settling here releases their entities before the
                // next setup, so per-iteration state cannot accumulate
                // across a measurement.
                setup_context.settle();
                let input = setup(&mut setup_context);
                setup_context.dispatch_pending_frames(|| true);
                setup_context.take_gpu_stats();
                MeasuredTaskInput {
                    input,
                    trace_scope: Some(TraceScope::start(
                        setup_context.foreground_journal_collector(),
                    )),
                    app: Some(setup_context.app.clone()),
                }
            },
            |measured_input| {
                iterations.set(iterations.get() + 1);
                let task = benchmark(&mut measured_input.input, &mut benchmark_context);
                benchmark_context.dispatch_pending_frames(|| true);
                let output = Rc::new(RefCell::new(None));
                let completion = foreground_executor.spawn({
                    let output = output.clone();
                    async move {
                        *output.borrow_mut() = Some(task.await);
                    }
                });
                let output = benchmark_context.run_until(|| output.borrow_mut().take());
                drop(completion);
                MeasuredTaskOutput {
                    trace_scope: measured_input.trace_scope.take(),
                    app: measured_input.app.take(),
                    report: report.clone(),
                    _output: output,
                }
            },
            criterion::BatchSize::PerIteration,
        );
        report.metrics.record_sample(iterations.get());
        self.replace_bencher(bencher);
    }

    /// Measures unpaced update and rendering work for an entity in its current window.
    ///
    /// Each iteration runs `update` against the entity in its current window. In
    /// renderer measurements, effects flush without drawing until the platform
    /// frame callback. The entity should be part of the window's render tree, such as the
    /// root view or a child of it.
    ///
    /// Each iteration first pumps at most the initial ready task count, delivering
    /// pending frames after every poll. It then runs `update` and delivers pending
    /// frames again. Nested actions and effects finish before frame delivery.
    /// This measures work and rendering cost, not display latency: there is no
    /// pacing, and the report's frame budget does not control execution.
    ///
    /// Frame events are collected through the GPUI frame profiler
    /// ([`crate::profiler::record_frame_event`]), which is enabled for the
    /// duration of the measurement.
    pub fn bench_renderer<V>(
        &mut self,
        view: Entity<V>,
        mut update: impl FnMut(&mut V, &mut Window, &mut Context<V>),
    ) where
        V: 'static + Render,
    {
        let mut cx = self.clone();
        self.bench_frames("bench_renderer", || {
            cx.with_window(view.entity_id(), |window, cx| {
                view.update(cx, |view, cx| update(view, window, cx));
            })
            .expect("cannot benchmark renderer for entity without a current window");
        });
    }

    fn bench_frames(&mut self, method: &str, mut step: impl FnMut()) {
        let bencher = self.take_bencher(method);
        let dispatcher = self.background_executor.dispatcher().clone();
        self.dispatch_pending_frames(|| true);
        self.take_gpu_stats();
        let collector = TraceScope::start(self.foreground_journal_collector());
        self.report.metrics.discard_pending();
        let mut iterations = 0;
        let mut benchmark = || {
            iterations += 1;
            dispatcher
                .as_threaded()
                .expect("validated in BenchAppContext::build")
                .run_ready_main_tasks_with(
                    || true,
                    || {
                        self.dispatch_pending_frames(|| true);
                    },
                );
            step();
            self.dispatch_pending_frames(|| true);
        };
        bencher.iter(&mut benchmark);

        let events = collector.finish();
        self.report.metrics.record_sample(iterations);
        self.report.record_frame_timings(events.frame_events.iter());
        self.report
            .record_foreground_events(events.foreground_events());
        self.record_gpu_stats();
        self.replace_bencher(bencher);
    }

    /// Measures finite rendering sessions with fresh, untimed setup for each iteration.
    ///
    /// `setup` returns session state, its window, and a shared stop flag.
    /// Loop turns pump at most the initial ready foreground task count, then call
    /// `input` with a zero-based turn number unless stopped. Pending frames are
    /// delivered after each task poll and input callback. Between polls, the stop
    /// flag and session deadline are checked. The ready batch snapshots a count,
    /// not task identities; rendering after a poll does not inject another input.
    /// This is an unpaced work-and-render policy, not OS event-loop emulation.
    /// Once stopped, only scheduled platform frame callbacks run until the window
    /// is clean and its final changes have been submitted for presentation.
    /// Pending animation callbacks alone do not delay completion.
    /// Turns run without pacing or explicit OS-thread yields. A clean turn need not draw.
    ///
    /// Store `true` with release ordering to stop. Stopping does not imply success:
    /// validate the workload in `Input::drop` or retained fixture state afterward.
    /// Setup, session state destruction, and report aggregation are outside both
    /// timing and tracing. Own outstanding tasks in `Input` so dropping it cancels
    /// them; do not detach session work that could leak into subsequent iterations.
    ///
    /// # Panics
    ///
    /// Panics if the window is removed or stopping and final presentation exceed `timeout`.
    /// The deadline is checked between polls and frames and cannot preempt a blocking task
    /// poll, input callback, draw, or present.
    pub fn bench_renderer_session<Input>(
        &mut self,
        timeout: Duration,
        mut setup: impl FnMut(&mut Self) -> (Input, AnyWindowHandle, Arc<AtomicBool>),
        mut input: impl FnMut(&mut Input, u64, &mut Window, &mut App),
    ) {
        let bencher = self.take_bencher("bench_renderer_session");
        let mut setup_context = self.clone();
        let mut benchmark_context = self.clone();
        let dispatcher = self.background_executor.dispatcher().clone();
        let dispatcher = dispatcher
            .as_threaded()
            .expect("validated in BenchAppContext::build");
        let report = self.report.clone();
        report.metrics.discard_pending();
        let iterations = std::cell::Cell::new(0);

        bencher.iter_batched_ref(
            || {
                setup_context.settle();
                let input = setup(&mut setup_context);
                setup_context.dispatch_pending_frames(|| true);
                setup_context.take_gpu_stats();
                MeasuredTaskInput {
                    input,
                    trace_scope: Some(TraceScope::start(
                        setup_context.foreground_journal_collector(),
                    )),
                    app: Some(setup_context.app.clone()),
                }
            },
            |measured_input| {
                iterations.set(iterations.get() + 1);
                let (state, window, stopped) = &mut measured_input.input;
                let started = Instant::now();
                let check_deadline = || {
                    assert!(
                        started.elapsed() < timeout,
                        "renderer session did not stop within {timeout:?} with final changes presented"
                    );
                };
                let can_poll = || {
                    check_deadline();
                    !stopped.load(Ordering::Acquire)
                };
                let is_finished = |cx: &Self| {
                    if !stopped.load(Ordering::Acquire) {
                        return false;
                    }
                    // Animation callbacks alone must not keep a stopped session alive.
                    let app = cx.app.borrow();
                    let window = app
                        .windows
                        .get(window.window_id())
                        .and_then(Option::as_deref)
                        .expect("renderer session window must remain open");
                    !window.invalidator.is_dirty() && !window.needs_present.get()
                };
                let dispatch_frames = |cx: &Self| {
                    check_deadline();
                    cx.dispatch_pending_frames(|| {
                        check_deadline();
                        !is_finished(cx)
                    });
                    check_deadline();
                };
                let mut frame = 0;
                loop {
                    check_deadline();
                    if is_finished(&benchmark_context) {
                        break;
                    }
                    if can_poll() {
                        dispatcher.run_ready_main_tasks_with(&can_poll, || {
                            dispatch_frames(&benchmark_context);
                        });
                        if !can_poll() {
                            continue;
                        }
                        benchmark_context
                            .update_window(*window, |_, window, cx| {
                                if can_poll() {
                                    input(state, frame, window, cx);
                                }
                            })
                            .expect("renderer session window must remain open");
                    }
                    dispatch_frames(&benchmark_context);
                    frame += 1;
                }
                MeasuredTaskOutput {
                    trace_scope: measured_input.trace_scope.take(),
                    app: measured_input.app.take(),
                    report: report.clone(),
                    _output: (),
                }
            },
            criterion::BatchSize::PerIteration,
        );
        report.metrics.record_sample(iterations.get());
        self.replace_bencher(bencher);
    }

    fn take_gpu_stats(&self) -> Vec<GpuStats> {
        take_gpu_stats(&self.app)
    }

    fn record_gpu_stats(&self) {
        for stats in self.take_gpu_stats() {
            self.report.record_gpu_stats(stats);
        }
    }

    fn dispatch_pending_frames(&self, mut should_continue: impl FnMut() -> bool) -> bool {
        let pending: Vec<_> = {
            let mut app = self.app.borrow_mut();
            app.windows
                .values_mut()
                .filter_map(|window| {
                    let window = window.as_deref_mut()?;
                    let handle = window.window_handle();
                    let platform_window = window
                        .platform_window
                        .as_test()
                        .expect("benchmark platform window");
                    platform_window
                        .frame_scheduled()
                        .then(|| (handle, platform_window.clone()))
                })
                .collect()
        };

        let mut dispatched = false;
        for (handle, window) in pending {
            if !should_continue() {
                break;
            }
            // An earlier callback may have closed another window in the batch.
            let is_open = self
                .app
                .borrow()
                .windows
                .get(handle.window_id())
                .and_then(Option::as_deref)
                .is_some();
            if is_open {
                dispatched |= window.simulate_scheduled_frame();
            }
        }
        dispatched
    }

    /// Adds an active window with an empty root view for benchmark setup.
    ///
    /// Activation is settled before returning so renderer measurements exercise
    /// foreground animation rather than the inactive-window frame throttle.
    pub fn add_empty_window(&mut self) -> BenchWindowContext<'a, 'measurement> {
        let bounds = {
            let app = self.app.borrow();
            Bounds::maximized(None, &app)
        };
        let window = {
            let mut app = self.app.borrow_mut();
            let window: AnyWindowHandle = app
                .open_window_sync(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    |_, cx| cx.new(|_| Empty),
                )
                .expect("failed to open benchmark window")
                .into();
            // An active renderer workload must not inherit the platform
            // callback's inactive-window animation throttle.
            app.update_window(window, |_, window, _| window.activate_window())
                .expect("failed to activate newly created benchmark window");
            window
        };

        self.run_until_idle();
        BenchWindowContext {
            cx: self.clone(),
            window,
        }
    }

    fn take_bencher(
        &self,
        benchmark_kind: &str,
    ) -> &'a mut criterion::Bencher<'measurement, BenchMeasurement> {
        self.bencher.borrow_mut().take().unwrap_or_else(|| {
            panic!("cannot start {benchmark_kind}: benchmark measurement is already running")
        })
    }

    fn replace_bencher(&self, bencher: &'a mut criterion::Bencher<'measurement, BenchMeasurement>) {
        let previous = self.bencher.borrow_mut().replace(bencher);
        assert!(
            previous.is_none(),
            "benchmark bencher was unexpectedly present after measurement"
        );
    }

    /// Runs GPUI benchmark teardown.
    ///
    /// Cancels any timers still armed on the shared dispatcher and drains the
    /// work that cancellation unblocks so they can't fire during a later
    /// benchmark; assumes no other `BenchAppContext` is live on this thread.
    pub fn teardown(mut self) {
        self.run_until_idle();
        self.update(|cx| {
            cx.quit();
        });
        self.run_until_idle();

        let dispatcher = self.background_executor.dispatcher();
        let dispatcher = dispatcher
            .as_threaded()
            .expect("validated in BenchAppContext::build");

        drop(self.app);
        drop(self.foreground_executor);

        for _ in 0..100 {
            if dispatcher.cancel_pending_timers() == 0 {
                return;
            }
            dispatcher.run_until_idle();
        }
        panic!(
            "benchmark teardown kept scheduling timers: {}",
            dispatcher.debug_state()
        );
    }
}

impl AppContext for BenchAppContext<'_, '_> {
    fn new<T: 'static>(&mut self, build_entity: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        let mut app = self.app.borrow_mut();
        app.new(build_entity)
    }

    fn reserve_entity<T: 'static>(&mut self) -> Reservation<T> {
        let mut app = self.app.borrow_mut();
        app.reserve_entity()
    }

    fn insert_entity<T: 'static>(
        &mut self,
        reservation: Reservation<T>,
        build_entity: impl FnOnce(&mut Context<T>) -> T,
    ) -> Entity<T> {
        let mut app = self.app.borrow_mut();
        app.insert_entity(reservation, build_entity)
    }

    fn update_entity<T: 'static, R>(
        &mut self,
        handle: &Entity<T>,
        update: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        let mut app = self.app.borrow_mut();
        app.update_entity(handle, update)
    }

    fn as_mut<'b, T>(&'b mut self, _: &Entity<T>) -> GpuiBorrow<'b, T>
    where
        T: 'static,
    {
        panic!("Cannot use as_mut with BenchAppContext. Call update() instead.")
    }

    fn read_entity<T, R>(&self, handle: &Entity<T>, read: impl FnOnce(&T, &App) -> R) -> R
    where
        T: 'static,
    {
        let app = self.app.borrow();
        app.read_entity(handle, read)
    }

    fn update_window<T, F>(&mut self, window: AnyWindowHandle, update: F) -> Result<T>
    where
        F: FnOnce(AnyView, &mut Window, &mut App) -> T,
    {
        let mut app = self.app.borrow_mut();
        app.update_window(window, update)
    }

    fn with_window<R>(
        &mut self,
        entity_id: EntityId,
        update: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        let mut app = self.app.borrow_mut();
        app.with_window(entity_id, update)
    }

    fn read_window<T, R>(
        &self,
        window: &WindowHandle<T>,
        read: impl FnOnce(Entity<T>, &App) -> R,
    ) -> Result<R>
    where
        T: 'static,
    {
        let app = self.app.borrow();
        app.read_window(window, read)
    }

    fn background_spawn<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static,
    {
        self.background_executor.spawn(future)
    }

    fn read_global<G, R>(&self, callback: impl FnOnce(&G, &App) -> R) -> R
    where
        G: Global,
    {
        let app = self.app.borrow();
        app.read_global(callback)
    }
}

/// A window-specific context for GPUI benchmarks.
///
/// This is separate from `VisualTestContext`; it provides access to a benchmark
/// window without exposing test-only helpers such as input simulation.
#[derive(Clone)]
pub struct BenchWindowContext<'a, 'measurement> {
    cx: BenchAppContext<'a, 'measurement>,
    window: AnyWindowHandle,
}

impl<'a, 'measurement> BenchWindowContext<'a, 'measurement> {
    /// Returns the underlying benchmark app context.
    pub fn app_context(&mut self) -> &mut BenchAppContext<'a, 'measurement> {
        &mut self.cx
    }

    /// Returns the window associated with this context.
    pub fn window_handle(&self) -> AnyWindowHandle {
        self.window
    }

    /// Runs queued foreground tasks on this thread and waits for in-flight
    /// background work to finish. Pending timers are not waited for.
    pub fn run_until_idle(&self) {
        self.cx.run_until_idle();
    }

    /// Updates the benchmark window.
    pub fn update<R>(&mut self, update: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        self.cx
            .update_window(self.window, |_, window, cx| update(window, cx))
            .expect("benchmark window was unexpectedly closed")
    }

    /// Resizes the window's content area as the platform does when the user drags its
    /// edge, through the window's resize callback. The next frame redraws at the new size.
    ///
    /// Must not be called from inside [`Self::update`]: the callback updates the window.
    pub fn simulate_resize(&mut self, size: Size<Pixels>) {
        let mut platform_window = {
            let mut app = self.cx.app.borrow_mut();
            app.windows
                .get_mut(self.window.window_id())
                .and_then(|window| window.as_deref_mut())
                .expect("benchmark window was unexpectedly closed")
                .platform_window
                .as_test()
                .expect("benchmark platform window")
                .clone()
        };
        platform_window.simulate_resize(size);
    }

    /// Measures unpaced window-level updates and rendering, for operations such as
    /// [`Self::simulate_resize`] that must run outside [`Self::update`].
    pub fn bench_window(&mut self, mut update: impl FnMut(&mut Self)) {
        let mut cx = self.cx.clone();
        cx.bench_frames("bench_window", || update(self));
    }
}

impl AppContext for BenchWindowContext<'_, '_> {
    fn new<T: 'static>(&mut self, build_entity: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.window
            .update(&mut self.cx, |_, _, cx| cx.new(build_entity))
            .expect("benchmark window was unexpectedly closed")
    }

    fn reserve_entity<T: 'static>(&mut self) -> Reservation<T> {
        self.cx.reserve_entity()
    }

    fn insert_entity<T: 'static>(
        &mut self,
        reservation: Reservation<T>,
        build_entity: impl FnOnce(&mut Context<T>) -> T,
    ) -> Entity<T> {
        self.window
            .update(&mut self.cx, |_, _, cx| {
                cx.insert_entity(reservation, build_entity)
            })
            .expect("benchmark window was unexpectedly closed")
    }

    fn update_entity<T: 'static, R>(
        &mut self,
        handle: &Entity<T>,
        update: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        self.cx.update_entity(handle, update)
    }

    fn as_mut<'b, T>(&'b mut self, handle: &Entity<T>) -> GpuiBorrow<'b, T>
    where
        T: 'static,
    {
        self.cx.as_mut(handle)
    }

    fn read_entity<T, R>(&self, handle: &Entity<T>, read: impl FnOnce(&T, &App) -> R) -> R
    where
        T: 'static,
    {
        self.cx.read_entity(handle, read)
    }

    fn update_window<T, F>(&mut self, window: AnyWindowHandle, update: F) -> Result<T>
    where
        F: FnOnce(AnyView, &mut Window, &mut App) -> T,
    {
        self.cx.update_window(window, update)
    }

    fn with_window<R>(
        &mut self,
        entity_id: EntityId,
        update: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        self.cx.with_window(entity_id, update)
    }

    fn read_window<T, R>(
        &self,
        window: &WindowHandle<T>,
        read: impl FnOnce(Entity<T>, &App) -> R,
    ) -> Result<R>
    where
        T: 'static,
    {
        self.cx.read_window(window, read)
    }

    fn background_spawn<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static,
    {
        self.cx.background_spawn(future)
    }

    fn read_global<G, R>(&self, callback: impl FnOnce(&G, &App) -> R) -> R
    where
        G: Global,
    {
        self.cx.read_global(callback)
    }
}

impl VisualContext for BenchWindowContext<'_, '_> {
    type Result<T> = Result<T>;

    fn window_handle(&self) -> AnyWindowHandle {
        self.window
    }

    fn update_window_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        update: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> Result<R> {
        let entity = entity.clone();
        self.cx
            .app
            .borrow_mut()
            .with_window(entity.entity_id(), |window, app| {
                entity.update(app, |entity, cx| update(entity, window, cx))
            })
            .ok_or_else(|| {
                anyhow!("entity has no current window; use `update` instead of `update_in`")
            })
    }

    fn new_window_entity<T: 'static>(
        &mut self,
        build_entity: impl FnOnce(&mut Window, &mut Context<T>) -> T,
    ) -> Result<Entity<T>> {
        self.window.update(&mut self.cx, |_, window, cx| {
            cx.new(|cx| build_entity(window, cx))
        })
    }

    fn replace_root_view<V>(
        &mut self,
        build_view: impl FnOnce(&mut Window, &mut Context<V>) -> V,
    ) -> Result<Entity<V>>
    where
        V: 'static + Render,
    {
        self.window.update(&mut self.cx, |_, window, cx| {
            window.replace_root(cx, build_view)
        })
    }

    fn focus<V>(&mut self, entity: &Entity<V>) -> Result<()>
    where
        V: Focusable,
    {
        self.window.update(&mut self.cx, |_, window, cx| {
            entity.read(cx).focus_handle(cx).focus(window, cx)
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "test-support")]
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::{rc::Rc, sync::Arc};

    use super::*;
    use crate::profiler::journal::install_test_foreground_journal;

    /// Runs `benchmark` under a wall-time primary with a fake counter as the
    /// secondary metric and returns the per-iteration values the report
    /// recorded for it.
    #[cfg(feature = "test-support")]
    fn secondary_values_per_iteration(
        counter: Arc<AtomicU64>,
        benchmark: impl Fn(&mut BenchAppContext, &Arc<AtomicU64>),
    ) -> Vec<u64> {
        let platform = bench_platform(None, Arc::new(crate::NoopTextSystem::new()));
        let report = BenchReport::default();
        let mut criterion = criterion::Criterion::default()
            .with_measurement(
                BenchMeasurement::new(criterion::measurement::WallTime).with_secondary(
                    "fake counter",
                    bench_metrics::FakeCounter::new(counter.clone()),
                ),
            )
            .without_plots()
            .sample_size(10)
            .warm_up_time(Duration::from_millis(1))
            .measurement_time(Duration::from_millis(1));

        criterion.bench_function("secondary_values_per_iteration", |bencher| {
            let mut cx = BenchAppContext::new_with_platform_and_report(
                platform.clone(),
                Some("secondary_values_per_iteration"),
                bencher,
                report.clone(),
            );
            // Fixture work outside the measured loop must not be attributed
            // to any iteration.
            counter.fetch_add(1_000_000, Ordering::SeqCst);
            benchmark(&mut cx, &counter);
            cx.teardown();
        });

        report
            .metrics()
            .values("fake counter")
            .expect("the fake counter was recorded")
            .into_iter()
            .map(|value| value as u64)
            .collect()
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn secondary_metric_is_normalized_per_iteration_for_bench_iter() {
        let values = secondary_values_per_iteration(Arc::new(AtomicU64::new(0)), |cx, counter| {
            cx.bench_iter(|_| {
                counter.fetch_add(11, Ordering::SeqCst);
            });
        });
        assert!(!values.is_empty());
        assert!(
            values.iter().all(|value| *value == 11),
            "each sample's total should be divided by its iteration count: {values:?}"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn secondary_metric_is_accumulated_across_per_iteration_batches() {
        let values = secondary_values_per_iteration(Arc::new(AtomicU64::new(0)), |cx, counter| {
            cx.bench_batched_task(
                |_| {
                    // Setup runs outside every measured interval.
                    counter.fetch_add(1_000, Ordering::SeqCst);
                },
                |(), cx| {
                    counter.fetch_add(11, Ordering::SeqCst);
                    cx.background_spawn(async {})
                },
            );
        });
        assert!(!values.is_empty());
        assert!(
            values.iter().all(|value| *value == 11),
            "PerIteration batches should sum to one per-iteration value: {values:?}"
        );
    }

    #[test]
    fn foreground_work_reports_long_task_without_window_draw() {
        let (journal, _journal_guard) = install_test_foreground_journal(1024, 64);
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let foreground_executor = ForegroundExecutor::new(dispatcher);

        let trace_scope = TraceScope::start(journal.collector());

        // A single foreground task poll that never touches a window, akin
        // to the stall a debounced background computation can cause.
        let task = foreground_executor.spawn(async move {
            std::thread::sleep(Duration::from_millis(60));
        });
        run_task_to_completion(&foreground_executor, task);

        let events = trace_scope.finish();
        assert!(
            events.frame_events.is_empty(),
            "no window was involved, so no frame events should be recorded"
        );

        let report = BenchReport::default();
        report.record_foreground_events(events.foreground_events());

        let summary = report
            .foreground_work()
            .expect("a long task poll should be reported even without a window draw");
        // The spawned task's own poll is one sample; the tiny wrapper poll
        // that observes its completion in `run_task_to_completion` folds
        // into a second, near-zero sample rather than being dropped.
        assert!(summary.count >= 1, "expected at least one recorded item");
        assert!(
            summary.max >= Duration::from_millis(55),
            "expected the long poll's duration to be recorded, got {:?}",
            summary.max
        );
        // `total` is an exact sum, while `max` may be rounded up to its
        // histogram bucket's boundary, so compare each against the expected
        // floor directly instead of against each other.
        assert!(
            summary.total >= Duration::from_millis(55),
            "expected the long poll's duration to be included in the total, got {:?}",
            summary.total
        );
    }

    #[test]
    fn foreground_work_excludes_setup_before_trace_scope_starts() {
        let (journal, _journal_guard) = install_test_foreground_journal(1024, 64);
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let foreground_executor = ForegroundExecutor::new(dispatcher);

        // Fixture/setup work that must not be attributed to the measurement:
        // a long poll recorded before the trace scope (and its journal
        // collector) is created.
        let setup_task = foreground_executor.spawn(async move {
            std::thread::sleep(Duration::from_millis(80));
        });
        run_task_to_completion(&foreground_executor, setup_task);

        let trace_scope = TraceScope::start(journal.collector());

        let measured_task = foreground_executor.spawn(async move {
            std::thread::sleep(Duration::from_millis(10));
        });
        run_task_to_completion(&foreground_executor, measured_task);

        let events = trace_scope.finish();
        let report = BenchReport::default();
        report.record_foreground_events(events.foreground_events());

        let summary = report
            .foreground_work()
            .expect("the measured task's poll should be reported");
        assert!(
            summary.max < Duration::from_millis(40),
            "setup work's 80ms poll must not leak into the measured summary, got {:?}",
            summary.max
        );
        assert!(
            summary.total < Duration::from_millis(40),
            "setup work's 80ms poll must not leak into the measured total, got {:?}",
            summary.total
        );
    }

    #[test]
    fn bench_task_reports_long_task_without_window() {
        let platform = bench_platform(None, Arc::new(crate::NoopTextSystem::new()));
        let report = BenchReport::default();
        let name = "bench_task_reports_long_task_without_window";

        let mut criterion = criterion::Criterion::default()
            .with_measurement(BenchMeasurement::new(criterion::measurement::WallTime))
            .without_plots()
            .sample_size(10)
            .warm_up_time(Duration::from_millis(1))
            .measurement_time(Duration::from_millis(1));

        criterion.bench_function(name, |bencher| {
            let mut cx = BenchAppContext::new_with_platform_and_report(
                platform.clone(),
                Some(name),
                bencher,
                report.clone(),
            );
            cx.bench_task(|cx| {
                cx.foreground_executor().spawn(async move {
                    std::thread::sleep(Duration::from_millis(20));
                })
            });
            cx.teardown();
        });

        let summary = report
            .foreground_work()
            .expect("bench_task should report foreground work with no window involved");
        assert!(
            summary.max >= Duration::from_millis(15),
            "expected a ~20ms task poll to be recorded, got {:?}",
            summary.max
        );
    }

    struct RecordingRenderer {
        atlas: Arc<dyn crate::PlatformAtlas>,
        next_frame_ms: u64,
        frame_times: Vec<Duration>,
        vertex_invocations: Vec<u64>,
        fragment_invocations: Vec<u64>,
    }

    impl RecordingRenderer {
        fn new(first_frame_ms: u64) -> Self {
            Self {
                atlas: Arc::new(crate::HeadlessAtlas::default()),
                next_frame_ms: first_frame_ms,
                frame_times: Vec::new(),
                vertex_invocations: Vec::new(),
                fragment_invocations: Vec::new(),
            }
        }
    }

    impl PlatformHeadlessRenderer for RecordingRenderer {
        fn render_scene_to_image(
            &mut self,
            _scene: &crate::Scene,
            size: crate::Size<crate::DevicePixels>,
        ) -> Result<image::RgbaImage> {
            Ok(image::RgbaImage::new(
                size.width.0.max(1) as u32,
                size.height.0.max(1) as u32,
            ))
        }

        fn render_scene(
            &mut self,
            _scene: &crate::Scene,
            _size: crate::Size<crate::DevicePixels>,
        ) -> Result<()> {
            let duration_ms = self.next_frame_ms;
            self.next_frame_ms = 2;
            self.frame_times.push(Duration::from_millis(duration_ms));
            self.vertex_invocations.push(120);
            self.fragment_invocations.push(4_096);
            Ok(())
        }

        fn sprite_atlas(&self) -> Arc<dyn crate::PlatformAtlas> {
            self.atlas.clone()
        }

        fn take_gpu_stats(&mut self) -> Result<GpuStats> {
            Ok(GpuStats {
                frame_times: std::mem::take(&mut self.frame_times),
                vertex_shader_invocations: std::mem::take(&mut self.vertex_invocations),
                fragment_shader_invocations: std::mem::take(&mut self.fragment_invocations),
            })
        }
    }

    #[test]
    fn bench_renderer_records_gpu_stats_and_excludes_setup_frames() {
        let platform = bench_platform(
            Some(Box::new(|| {
                // Setup frame reports an unmistakable 500ms GPU duration that must be discarded.
                Ok(Some(Box::new(RecordingRenderer::new(500))))
            })),
            Arc::new(crate::NoopTextSystem::new()),
        );
        let report = BenchReport::default();
        let name = "bench_renderer_records_gpu_stats_and_excludes_setup_frames";

        let mut criterion = criterion::Criterion::default()
            .with_measurement(BenchMeasurement::new(criterion::measurement::WallTime))
            .without_plots()
            .sample_size(10)
            .warm_up_time(Duration::from_millis(1))
            .measurement_time(Duration::from_millis(1));

        criterion.bench_function(name, |bencher| {
            let mut cx = BenchAppContext::new_with_platform_and_report(
                platform.clone(),
                Some(name),
                bencher,
                report.clone(),
            );
            let mut window = cx.add_empty_window();
            let view = window.update(|window, cx| window.replace_root(cx, |_, _| Empty));
            cx.run_until_idle();
            cx.bench_renderer(view, |_, _, cx| cx.notify());
            cx.teardown();
        });

        let snapshot = report.frame_snapshot.borrow();
        assert!(
            snapshot.gpu_frame_time.len() > 0,
            "measured GPU frames should be recorded"
        );
        assert!(
            Duration::from_nanos(snapshot.gpu_frame_time.max()) < Duration::from_millis(50),
            "setup frame's 500ms GPU time must be discarded, got {:?}",
            Duration::from_nanos(snapshot.gpu_frame_time.max())
        );
        assert_eq!(snapshot.gpu_vertex_invocations.min, 120);
        assert_eq!(snapshot.gpu_vertex_invocations.max, 120);
        assert_eq!(snapshot.gpu_fragment_invocations.min, 4_096);
        assert_eq!(snapshot.gpu_fragment_invocations.max, 4_096);
    }

    #[test]
    fn bench_batched_task_records_gpu_stats_before_output_closes_window() {
        struct ClosingWindow(crate::AsyncWindowContext);

        impl Drop for ClosingWindow {
            fn drop(&mut self) {
                self.0
                    .update(|window, _| window.remove_window())
                    .expect("closing test window should succeed");
            }
        }

        let platform = bench_platform(
            Some(Box::new(|| {
                // Setup frame reports an unmistakable 500ms GPU duration that must be discarded.
                Ok(Some(Box::new(RecordingRenderer::new(500))))
            })),
            Arc::new(crate::NoopTextSystem::new()),
        );
        let report = BenchReport::default();
        let name = "bench_batched_task_records_gpu_stats_before_output_closes_window";

        let mut criterion = criterion::Criterion::default()
            .with_measurement(BenchMeasurement::new(criterion::measurement::WallTime))
            .without_plots()
            .sample_size(10)
            .warm_up_time(Duration::from_millis(1))
            .measurement_time(Duration::from_millis(1));

        criterion.bench_function(name, |bencher| {
            let mut cx = BenchAppContext::new_with_platform_and_report(
                platform.clone(),
                Some(name),
                bencher,
                report.clone(),
            );
            cx.bench_batched_task(
                |cx| {
                    let mut window = cx.add_empty_window();
                    window.update(|window, cx| {
                        window.replace_root(cx, |_, _| Empty);
                    });
                    window
                },
                |window, _cx| {
                    let closing = window.update(|window, cx| {
                        window.replace_root(cx, |_, _| Empty);
                        ClosingWindow(window.to_async(cx))
                    });
                    Task::ready(closing)
                },
            );
            cx.teardown();
        });

        let snapshot = report.frame_snapshot.borrow();
        assert!(
            snapshot.gpu_frame_time.len() > 0,
            "GPU frames should be recorded before MeasuredTaskOutput drops and closes the window"
        );
        assert_eq!(
            snapshot.gpu_frame_time.len(),
            snapshot.draw.len(),
            "every measured draw should have a matching GPU frame time"
        );
        assert!(
            Duration::from_nanos(snapshot.gpu_frame_time.max()) < Duration::from_millis(50),
            "setup frame's 500ms GPU time must be discarded, got {:?}",
            Duration::from_nanos(snapshot.gpu_frame_time.max())
        );
        assert_eq!(snapshot.gpu_vertex_invocations.min, 120);
        assert_eq!(snapshot.gpu_fragment_invocations.min, 4_096);
    }

    #[test]
    fn bench_renderer_skips_unsupported_gpu_stats_without_failing() {
        struct UnsupportedRenderer {
            atlas: Arc<dyn crate::PlatformAtlas>,
        }

        impl PlatformHeadlessRenderer for UnsupportedRenderer {
            fn render_scene_to_image(
                &mut self,
                _scene: &crate::Scene,
                size: crate::Size<crate::DevicePixels>,
            ) -> Result<image::RgbaImage> {
                Ok(image::RgbaImage::new(
                    size.width.0.max(1) as u32,
                    size.height.0.max(1) as u32,
                ))
            }

            fn render_scene(
                &mut self,
                _scene: &crate::Scene,
                _size: crate::Size<crate::DevicePixels>,
            ) -> Result<()> {
                Ok(())
            }

            fn sprite_atlas(&self) -> Arc<dyn crate::PlatformAtlas> {
                self.atlas.clone()
            }
        }

        let platform = bench_platform(
            Some(Box::new(|| {
                Ok(Some(Box::new(UnsupportedRenderer {
                    atlas: Arc::new(crate::HeadlessAtlas::default()),
                })))
            })),
            Arc::new(crate::NoopTextSystem::new()),
        );
        let report = BenchReport::default();
        let name = "bench_renderer_skips_unsupported_gpu_stats_without_failing";

        let mut criterion = criterion::Criterion::default()
            .with_measurement(BenchMeasurement::new(criterion::measurement::WallTime))
            .without_plots()
            .sample_size(10)
            .warm_up_time(Duration::from_millis(1))
            .measurement_time(Duration::from_millis(1));

        criterion.bench_function(name, |bencher| {
            let mut cx = BenchAppContext::new_with_platform_and_report(
                platform.clone(),
                Some(name),
                bencher,
                report.clone(),
            );
            let mut window = cx.add_empty_window();
            let view = window.update(|window, cx| window.replace_root(cx, |_, _| Empty));
            cx.run_until_idle();
            cx.bench_renderer(view, |_, _, cx| cx.notify());
            cx.teardown();
        });

        let snapshot = report.frame_snapshot.borrow();
        assert!(snapshot.gpu_frame_time.is_empty());
        assert_eq!(snapshot.gpu_vertex_invocations.samples, 0);
        assert_eq!(snapshot.gpu_fragment_invocations.samples, 0);
    }

    #[test]
    fn task_completion_supports_non_send_foreground_output() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let background_executor = BackgroundExecutor::new(dispatcher.clone());
        let foreground_executor = ForegroundExecutor::new(dispatcher);
        let (sender, receiver) = futures::channel::oneshot::channel();

        background_executor
            .spawn(async move {
                sender
                    .send(())
                    .expect("foreground receiver should remain alive");
            })
            .detach();
        let expected_output = Rc::new(42);
        let task_output = expected_output.clone();
        let task = foreground_executor.spawn(async move {
            receiver.await.expect("background task should send a value");
            task_output
        });

        let output = run_task_to_completion(&foreground_executor, task);
        assert!(
            Rc::ptr_eq(&output, &expected_output),
            "task runner should preserve non-Send foreground output"
        );
    }
}
