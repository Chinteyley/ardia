#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod hist;
mod names;
mod record;
pub mod report;
mod runloop;
pub mod strict;
pub mod trace;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

pub use hist::{BUCKETS, Histogram, Snapshot, bucket_of, bucket_range};
pub use names::{FrameMetric, FrameSlot, InputKind, Span, field_name};
pub use record::{
    ActionRow, CommandGuard, ENABLED, FRAME_BUDGET_US, FramePacer, Hang, InputLatency,
    LATENCY_BAND_NAMES, LATENCY_BANDS_US, Opening, PresentedFrame, STALL_FLOOR_US, SpanGuard,
    WindowFrames, actions, command, current_span, hang_total, input_waited, keystroke_began,
    keystroke_handled, latency_band, main_busy_for, mark_main_thread, note_input,
    note_window_input, now_ns, recent_hangs, record, record_input_latency, record_latency_since,
    record_since, set_action_in_flight, span, static_bytes, window_opening,
};

pub const ENV: &str = "ARDIA_PROFILE";
pub const TELEMETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    On,
    Summary,
    Trace,
}

impl Mode {
    pub fn from_env(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("1" | "summary" | "log") => Mode::Summary,
            Some("trace") => Mode::Trace,
            _ => Mode::On,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::On => "on",
            Mode::Summary => "summary",
            Mode::Trace => "trace",
        }
    }

    fn tick(self) -> Duration {
        match self {
            Mode::On => Duration::from_secs(60),
            Mode::Summary => Duration::from_secs(10),
            Mode::Trace => Duration::from_secs(5),
        }
    }
}

pub type Sink = Arc<dyn Fn(&'static str, Map<String, Value>, &str) + Send + Sync>;
pub type Consent = Arc<dyn Fn() -> Option<String> + Send + Sync>;

struct Started {
    mode: Mode,
    at: Instant,
    trace_path: Option<PathBuf>,
}

static STARTED: OnceLock<Started> = OnceLock::new();
static TELEMETRY: Mutex<Option<(Consent, Sink)>> = Mutex::new(None);
static STOPPING: AtomicBool = AtomicBool::new(false);

pub fn start(mode: Mode, data_dir: Option<&Path>) -> bool {
    if !ENABLED {
        return false;
    }
    mark_main_thread();
    let at = Instant::now();
    let trace_path = (mode == Mode::Trace).then(|| {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        data_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("profile-{stamp}.json"))
    });
    if STARTED
        .set(Started {
            mode,
            at,
            trace_path,
        })
        .is_err()
    {
        return false;
    }
    if mode == Mode::Trace {
        trace::start(trace::CAPACITY);
    }
    if strict::enabled() {
        log::info!(target: "ardia::strict", "strict mode on: main-thread blocking, frames over {} ms and allocation-heavy frames are logged (ARDIA_STRICT=0 silences)", strict::FRAME_LIMIT_US / 1_000);
    }
    let watching = runloop::install();
    let spawned = std::thread::Builder::new()
        .name("ardia-profile".into())
        .spawn(move || report_loop(mode, at));
    if let Err(problem) = spawned {
        log::warn!("profiling can't report: {problem}");
    }
    log::info!(
        "profiling {} (main-thread stalls {}{})",
        mode.name(),
        if watching { "watched" } else { "not watched" },
        crate::trace_path()
            .map(|p| format!(", trace at {}", p.display()))
            .unwrap_or_default()
    );
    true
}

pub fn mode() -> Option<Mode> {
    STARTED.get().map(|s| s.mode)
}

pub fn trace_path() -> Option<&'static Path> {
    STARTED.get().and_then(|s| s.trace_path.as_deref())
}

pub fn snapshot_json() -> Value {
    let started = STARTED.get();
    let mut snapshot = report::snapshot_json(
        started.map(|s| s.mode.name()).unwrap_or("off"),
        started.map(|s| s.at),
    );
    if let Some(fields) = snapshot.as_object_mut() {
        fields.insert("strict".into(), strict::snapshot_json());
    }
    snapshot
}

pub fn set_telemetry(consent: Consent, sink: Sink) {
    if let Ok(mut slot) = TELEMETRY.lock() {
        *slot = Some((consent, sink));
    }
}

pub fn flush() {
    write_trace(trace::write);
}

fn write_trace(write: fn(&Path) -> std::io::Result<usize>) {
    if let Some(path) = trace_path()
        && let Err(problem) = write(path)
    {
        log::warn!("the profile trace wasn't written: {problem}");
    }
}

pub fn stop() {
    STOPPING.store(true, Ordering::Relaxed);
    write_trace(trace::finish);
}

#[cfg(test)]
pub(crate) fn reset_telemetry_for_tests() {
    STOPPING.store(false, Ordering::Relaxed);
    if let Ok(mut slot) = TELEMETRY.lock() {
        *slot = None;
    }
}

fn report_loop(mode: Mode, started: Instant) {
    let mut telemetry = report::Telemetry::new(started);
    let mut last_summary: Option<report::Totals> = None;
    let mut written = 0;
    let mut last_telemetry = Instant::now();
    while !STOPPING.load(Ordering::Relaxed) {
        std::thread::sleep(mode.tick());
        if mode == Mode::Summary {
            let now = report::totals();
            log::info!(target: "ardia::profile", "{}", report::summary_text(last_summary.as_ref(), &now, 10));
            last_summary = Some(now);
        }
        if mode == Mode::Trace && trace::pushed() != written {
            written = trace::pushed();
            flush();
        }
        if last_telemetry.elapsed() >= Duration::from_secs(60) {
            last_telemetry = Instant::now();
            send_telemetry(&mut telemetry, Instant::now(), TELEMETRY_INTERVAL);
        }
    }
}

fn send_telemetry(telemetry: &mut report::Telemetry, now: Instant, interval: Duration) -> usize {
    let wired = TELEMETRY.lock().ok().and_then(|slot| slot.clone());
    let Some((consent, sink)) = wired else {
        telemetry.tick(None, now, interval);
        return 0;
    };
    let epoch = consent();
    let Some(epoch) = epoch.filter(|epoch| !epoch.is_empty()) else {
        telemetry.tick(None, now, interval);
        return 0;
    };
    let events = telemetry.tick(Some(&epoch), now, interval);
    let sent = events.len();
    for (name, fields) in events {
        sink(name, fields, &epoch);
    }
    sent
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(crate) static GLOBALS: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        GLOBALS.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn modes_come_from_the_environment() {
        assert_eq!(Mode::from_env(None), Mode::On);
        assert_eq!(Mode::from_env(Some("0")), Mode::On);
        assert_eq!(Mode::from_env(Some("1")), Mode::Summary);
        assert_eq!(Mode::from_env(Some("trace")), Mode::Trace);
    }

    #[test]
    fn spans_land_in_their_histogram_and_track_the_current_span() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        {
            let _outer = span(Span::OmniboxQuery);
            assert_eq!(current_span(), Some(Span::OmniboxQuery));
            {
                let _inner = span(Span::FaviconDecode);
                assert_eq!(current_span(), Some(Span::FaviconDecode));
            }
            assert_eq!(current_span(), Some(Span::OmniboxQuery));
        }
        assert_eq!(current_span(), None);
        record(Span::EngineReply, Duration::from_millis(3));
        let totals = report::totals();
        assert_eq!(totals.spans[Span::OmniboxQuery as usize].count, 1);
        assert_eq!(totals.spans[Span::FaviconDecode as usize].count, 1);
        let reply = totals.spans[Span::EngineReply as usize];
        assert_eq!(reply.count, 1);
        assert_eq!(reply.max_us, 3_000);
    }

    pub(crate) fn drawn(start: Instant, phases_ms: [u64; 3], handoff_ms: u64) -> PresentedFrame {
        let [layout, prepaint, paint] = phases_ms.map(Duration::from_millis);
        let draw_end = start + layout + prepaint + paint;
        PresentedFrame {
            draw_start: start,
            layout_start: start,
            layout,
            prepaint,
            paint,
            draw_end,
            submitted_at: draw_end + Duration::from_millis(handoff_ms),
            target_presented_at: None,
        }
    }

    fn frame(slot: FrameSlot, window: u64, start: Instant, phases_ms: [u64; 3]) -> Instant {
        let drawn = drawn(start, phases_ms, 0);
        record::record_frame(slot, window, &drawn, 0);
        drawn.submitted_at
    }

    #[test]
    fn frames_split_into_phases_and_count_late_and_dropped_frames() {
        let _guard = lock();
        record::reset_for_tests();
        let mut window = WindowFrames::new(FrameSlot::Settings, 9);
        let mut at = Instant::now();
        for _ in 0..5 {
            window.presented(&drawn(at, [2, 1, 1], 1));
            at += Duration::from_micros(FRAME_BUDGET_US);
        }
        at += Duration::from_micros(FRAME_BUDGET_US);
        window.presented(&drawn(at, [20, 1, 1], 1));
        let totals = report::totals();
        let index = FrameSlot::Settings as usize;
        assert_eq!(totals.frame_counts[index], [6, 1, 2]);
        let layout = totals.frames[index][FrameMetric::Layout as usize];
        assert_eq!(layout.count, 6);
        assert_eq!(layout.max_us, 20_000);
        let metric = |metric: FrameMetric| totals.frames[index][metric as usize];
        assert_eq!(metric(FrameMetric::Draw).max_us, 22_000);
        assert_eq!(metric(FrameMetric::Handoff).max_us, 1_000);
        assert_eq!(metric(FrameMetric::Frame).max_us, 23_000);
        assert_eq!(totals.frame_counts[FrameSlot::Main as usize], [0, 0, 0]);
    }

    #[test]
    fn a_frame_with_a_target_is_late_only_when_handed_off_after_it() {
        let start = Instant::now();
        let mut early = drawn(start, [10, 5, 5], 2);
        early.target_presented_at = Some(start + Duration::from_millis(25));
        assert!(!early.late(), "22 ms of work still made a 25 ms target");
        let mut missed = drawn(start, [1, 1, 1], 1);
        missed.target_presented_at = Some(start + Duration::from_millis(2));
        assert!(missed.late(), "4 ms of work missed a 2 ms target");
        assert!(
            drawn(start, [10, 5, 1], 1).late(),
            "no target: the 16.7 ms budget"
        );
        assert!(!drawn(start, [10, 4, 1], 1).late());
    }

    #[test]
    fn the_phases_run_back_to_back_from_the_layout_start() {
        let start = Instant::now();
        let mut frame = drawn(start, [3, 4, 5], 2);
        frame.draw_start = start - Duration::from_millis(1);
        assert_eq!(frame.prepaint_start(), start + Duration::from_millis(3));
        assert_eq!(frame.paint_start(), start + Duration::from_millis(7));
        assert_eq!(frame.draw(), Duration::from_millis(13));
        assert_eq!(frame.handoff(), Duration::from_millis(2));
        assert_eq!(frame.total(), Duration::from_millis(15));
    }

    fn targeted(target: Instant) -> PresentedFrame {
        let mut frame = drawn(target - Duration::from_millis(6), [1, 1, 1], 0);
        frame.target_presented_at = Some(target);
        frame
    }

    #[test]
    fn dropped_frames_are_counted_against_the_display_refresh_the_targets_show() {
        let refresh = Duration::from_micros(8_333);
        let mut pacer = FramePacer::default();
        let mut target = Instant::now() + Duration::from_secs(1);
        let mut dropped = 0;
        for _ in 0..6 {
            dropped += pacer.dropped(&targeted(target));
            target += refresh;
        }
        assert_eq!(dropped, 0);
        assert_eq!(pacer.refresh_us(), Some(8_333));
        target += refresh * 2;
        assert_eq!(
            pacer.dropped(&targeted(target)),
            2,
            "three refreshes since the last target at 120 Hz is two missed"
        );
        target += Duration::from_millis(400);
        assert_eq!(
            pacer.dropped(&targeted(target)),
            0,
            "an idle gap isn't a drop"
        );
        let mut slow = FramePacer::default();
        let mut target = Instant::now() + Duration::from_secs(1);
        for _ in 0..12 {
            assert_eq!(
                slow.dropped(&targeted(target)),
                0,
                "a steady 60 Hz display drops nothing"
            );
            target += Duration::from_micros(16_667);
        }
    }

    #[test]
    fn input_latency_lands_per_window_and_kind_with_bands_and_late_counts() {
        let _guard = lock();
        record::reset_for_tests();
        let event_time = Instant::now();
        let sample = |kind, ms, late| InputLatency {
            kind,
            event_time,
            presented_time: event_time + Duration::from_millis(ms),
            late,
        };
        let window = WindowFrames::new(FrameSlot::Main, 4);
        window.input_latency(&sample(InputKind::Scroll, 12, Some(false)));
        window.input_latency(&sample(InputKind::Scroll, 40, Some(true)));
        window.input_latency(&sample(InputKind::Momentum, 20, None));
        record_input_latency(
            FrameSlot::Little,
            &sample(InputKind::Magnify, 150, Some(true)),
        );
        let totals = report::totals();
        let scroll = &totals.inputs[FrameSlot::Main as usize][InputKind::Scroll as usize];
        assert_eq!(scroll.latency.count, 2);
        assert_eq!(scroll.latency.max_us, 40_000);
        assert_eq!(scroll.late, 1);
        assert_eq!(scroll.bands, [1, 0, 1, 0, 0]);
        let momentum = &totals.inputs[FrameSlot::Main as usize][InputKind::Momentum as usize];
        assert_eq!((momentum.latency.count, momentum.late), (1, 0));
        assert_eq!(momentum.bands, [0, 1, 0, 0, 0]);
        let magnify = &totals.inputs[FrameSlot::Little as usize][InputKind::Magnify as usize];
        assert_eq!(magnify.bands, [0, 0, 0, 0, 1]);
        assert_eq!(
            totals.inputs[FrameSlot::Settings as usize][InputKind::Scroll as usize]
                .latency
                .count,
            0
        );
        assert_eq!(latency_band(16_666), 0);
        assert_eq!(latency_band(16_667), 1);
        assert_eq!(latency_band(100_000), 4);
    }

    #[test]
    fn a_window_open_is_timed_to_its_first_frame() {
        let _guard = lock();
        record::reset_for_tests();
        let opening = window_opening(FrameSlot::Settings);
        std::thread::sleep(Duration::from_millis(5));
        opening.opened(77);
        frame(FrameSlot::Settings, 12, Instant::now(), [1, 1, 1]);
        assert_eq!(
            report::totals().spans[Span::FirstFrameSettings as usize].count,
            0,
            "another window's frame doesn't end the wait"
        );
        frame(FrameSlot::Settings, 77, Instant::now(), [1, 1, 1]);
        frame(FrameSlot::Settings, 77, Instant::now(), [1, 1, 1]);
        let totals = report::totals();
        assert_eq!(totals.spans[Span::OpenSettingsWindow as usize].count, 1);
        let first = totals.spans[Span::FirstFrameSettings as usize];
        assert_eq!(first.count, 1);
        assert!(first.max_us >= 5_000);
    }

    #[test]
    fn a_long_main_thread_turn_is_a_stall_named_after_its_slowest_span() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        let t0 = now_ns();
        record::main_busy_began(t0);
        record(Span::SessionSave, Duration::from_millis(30));
        record(Span::OmniboxQuery, Duration::from_millis(300));
        record::main_busy_ended(t0 + 450_000_000);
        let hangs = recent_hangs();
        assert_eq!(hangs.len(), 1);
        assert_eq!(hangs[0].culprit, "omnibox.query");
        assert!(hangs[0].us >= 450_000);
        let totals = report::totals();
        assert_eq!(totals.stalls, [1, 0, 0, 0, 0, 0]);
        let t1 = now_ns();
        record::main_busy_began(t1);
        record::main_busy_ended(t1 + 1_000_000);
        assert_eq!(recent_hangs().len(), 1, "a short turn isn't a stall");
        let t2 = now_ns();
        record::main_busy_began(t2);
        keystroke_began();
        keystroke_handled(Some("workspace::NewTab"));
        record::main_busy_ended(t2 + 2_500_000_000);
        assert_eq!(report::totals().stalls, [1, 0, 0, 1, 0, 0]);
        assert_eq!(actions()[0].name, "workspace::NewTab");
    }

    #[test]
    fn a_freeze_reports_how_long_input_waited_and_the_journey_in_flight() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        input_waited(Duration::from_millis(900));
        set_action_in_flight(|| "switchTab");
        record::main_busy_began(now_ns());
        input_waited(Duration::from_millis(120));
        input_waited(Duration::from_millis(380));
        input_waited(Duration::from_millis(40));
        record::main_busy_ended(now_ns() + 600_000_000);
        let hang = recent_hangs()[0];
        assert_eq!(hang.input_wait_us, 380_000);
        assert_eq!(hang.action_in_flight, "switchTab");
        let fields = report::freeze_event(&hang, Duration::from_secs(60));
        assert_eq!(fields["input_wait_ms"], 380);
        assert_eq!(fields["action_in_flight"], "switchTab");
        record::main_busy_began(now_ns());
        record::main_busy_ended(now_ns() + 700_000_000);
        let quiet = recent_hangs()[0];
        assert_eq!(
            quiet.input_wait_us, 0,
            "each turn starts with no input waiting"
        );
        let off_main = std::thread::spawn(|| input_waited(Duration::from_millis(500)));
        off_main.join().unwrap();
        record::main_busy_began(now_ns());
        record::main_busy_ended(now_ns() + 800_000_000);
        assert_eq!(recent_hangs()[0].input_wait_us, 0);
        record::reset_for_tests();
        record::main_busy_began(now_ns());
        record::main_busy_ended(now_ns() + 500_000_000);
        assert_eq!(recent_hangs()[0].action_in_flight, "none");
    }

    #[test]
    fn async_reply_wait_never_claims_a_main_thread_freeze_and_activities_have_no_dots() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        record::main_busy_began(now_ns());
        record(Span::EngineReply, Duration::from_millis(700));
        record(Span::WebkitReply, Duration::from_millis(650));
        record_latency_since(
            Span::SettingsQuery,
            Instant::now()
                .checked_sub(Duration::from_millis(600))
                .unwrap_or_else(Instant::now),
        );
        record(Span::SessionSave, Duration::from_millis(300));
        record::main_busy_ended(now_ns() + 500_000_000);
        let hang = recent_hangs()[0];
        assert_eq!(hang.culprit, "session.save");
        assert!(report::totals().spans[Span::SettingsQuery as usize].count >= 1);
        let fields = report::freeze_event(&hang, Duration::from_secs(60));
        assert_eq!(fields["activity"], "session_save");
        for span in Span::ALL {
            let emitted = names::field_name(span.name());
            assert!(!emitted.contains('.'), "{emitted} still has a dot");
        }
        for slot in FrameSlot::ALL {
            let emitted = names::field_name(slot.trace_name(FrameMetric::Frame));
            assert!(!emitted.contains('.'), "{emitted} still has a dot");
        }
    }

    #[test]
    fn a_slow_main_thread_span_is_a_stall_even_when_nested_run_loops_split_its_turn() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        {
            let _open = span(Span::OpenSettingsWindow);
            {
                let _inner = span(Span::SettingsQuery);
                std::thread::sleep(Duration::from_millis(260));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let hangs = recent_hangs();
        assert_eq!(
            hangs.len(),
            1,
            "the outer span covers the inner one: one stall"
        );
        assert_eq!(hangs[0].culprit, "settings.query");
        record::main_busy_began(hangs[0].at_ns + 1);
        record::main_busy_ended(hangs[0].at_ns + 400_000_000);
        assert_eq!(
            recent_hangs().len(),
            1,
            "the turn holding it isn't counted again"
        );
        let off_main = std::thread::spawn(|| {
            let _span = span(Span::SyncCycle);
            std::thread::sleep(Duration::from_millis(260));
        });
        off_main.join().unwrap();
        assert_eq!(
            recent_hangs().len(),
            1,
            "background work isn't a main-thread stall"
        );
    }

    #[test]
    fn nothing_is_submitted_while_sharing_is_off() {
        let _guard = lock();
        record::reset_for_tests();
        let started = Instant::now();
        let mut telemetry = report::Telemetry::new(started);
        record(Span::OmniboxQuery, Duration::from_millis(4));
        record::note_stall(now_ns(), 900_000, "sync.cycle");
        let later = started + Duration::from_secs(7_200);
        assert!(telemetry.tick(None, started, TELEMETRY_INTERVAL).is_empty());
        assert!(telemetry.tick(None, later, TELEMETRY_INTERVAL).is_empty());
        let sent = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let seen = sent.clone();
        set_telemetry(
            Arc::new(|| None),
            Arc::new(move |name, _, _| seen.lock().unwrap().push(name)),
        );
        record::note_stall(now_ns(), 900_000, "sync.cycle");
        assert_eq!(send_telemetry(&mut telemetry, later, Duration::ZERO), 0);
        assert!(sent.lock().unwrap().is_empty());
        let on_at = later + Duration::from_secs(1);
        assert!(
            telemetry
                .tick(Some("a"), on_at, TELEMETRY_INTERVAL)
                .is_empty(),
            "turning sharing on sends nothing from before, it starts a baseline"
        );
        record::period_began_at(now_ns().saturating_sub(10_000_000));
        record(Span::OmniboxQuery, Duration::from_millis(6));
        record::note_stall(record::ns_at(on_at) + 1, 500_000, "omnibox.query");
        let events = telemetry.tick(Some("a"), on_at + TELEMETRY_INTERVAL, TELEMETRY_INTERVAL);
        let names: Vec<&str> = events.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["app_freeze", "perf_gpui", "perf_omnibox"]);
        let freeze = &events[0].1;
        assert_eq!(freeze["freeze_duration"], "400ms_1s");
        assert_eq!(freeze["activity"], "omnibox_query");
        let omnibox = &events[2].1;
        assert_eq!(omnibox["samples"], 1);
        assert_eq!(omnibox["max_ms"], 6.0);
        let perf = &events[1].1;
        assert_eq!(perf["main_stall_500ms_1s"], 1);
        assert_eq!(perf["main_stall_250_500ms"], 0);
        assert!(perf.get("omnibox_query_count").is_none());
        assert!(telemetry.tick(None, on_at, TELEMETRY_INTERVAL).is_empty());
        *TELEMETRY.lock().unwrap() = None;
    }

    #[test]
    fn pending_input_belongs_to_the_window_it_happened_in() {
        let _guard = lock();
        record::reset_for_tests();
        let clock = record::freeze_clock(1_000_000);
        let at = clock.now();
        frame(FrameSlot::Main, 1, at, [1, 1, 1]);
        frame(FrameSlot::Main, 2, at, [1, 1, 1]);
        note_window_input(1);
        frame(
            FrameSlot::Main,
            2,
            clock.advance(Duration::from_millis(2)),
            [1, 1, 1],
        );
        let input = |totals: &report::Totals| {
            totals.frames[FrameSlot::Main as usize][FrameMetric::InputToFrame as usize].count
        };
        assert_eq!(
            input(&report::totals()),
            0,
            "another window's frame doesn't answer this window's input"
        );
        frame(
            FrameSlot::Main,
            1,
            clock.advance(Duration::from_millis(2)),
            [1, 1, 1],
        );
        assert_eq!(input(&report::totals()), 1);
    }

    #[test]
    fn windows_whose_ids_share_a_slot_keep_their_own_pending_input() {
        let _guard = lock();
        record::reset_for_tests();
        let clock = record::freeze_clock(1_000_000);
        let at = clock.now();
        frame(FrameSlot::Main, 1, at, [1, 1, 1]);
        frame(FrameSlot::Main, 17, at, [1, 1, 1]);
        note_window_input(1);
        frame(
            FrameSlot::Main,
            17,
            clock.advance(Duration::from_millis(2)),
            [1, 1, 1],
        );
        let input = |totals: &report::Totals| {
            totals.frames[FrameSlot::Main as usize][FrameMetric::InputToFrame as usize].count
        };
        assert_eq!(input(&report::totals()), 0);
        frame(
            FrameSlot::Main,
            1,
            clock.advance(Duration::from_millis(2)),
            [1, 1, 1],
        );
        assert_eq!(
            input(&report::totals()),
            1,
            "window 17's frame left window 1's input pending"
        );
    }

    #[test]
    fn a_span_that_began_before_a_period_change_is_not_counted_in_the_new_period() {
        let _guard = lock();
        record::reset_for_tests();
        let started = Instant::now();
        let mut telemetry = report::Telemetry::new(started);
        assert!(
            telemetry
                .tick(Some("a"), started, TELEMETRY_INTERVAL)
                .is_empty()
        );
        let crossing = span(Span::SessionSave);
        let changed = started + TELEMETRY_INTERVAL;
        assert!(
            telemetry
                .tick(Some("b"), changed, TELEMETRY_INTERVAL)
                .is_empty()
        );
        drop(crossing);
        drop(span(Span::SettingsQuery));
        let events = telemetry.tick(Some("b"), changed + TELEMETRY_INTERVAL, TELEMETRY_INTERVAL);
        let (_, perf) = events
            .iter()
            .find(|(name, _)| *name == "perf_gpui")
            .expect("perf");
        assert_eq!(perf["settings_query_count"], 1);
        assert!(
            perf.get("session_save_count").is_none(),
            "a span that started under the earlier period landed in the new one"
        );
    }

    fn span_count(span: Span) -> u64 {
        report::totals().spans[span as usize].count
    }

    #[test]
    fn a_span_begun_on_the_clock_reading_a_period_starts_at_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        let _clock = record::freeze_clock(1_000_000);
        mark_main_thread();
        let crossing = span(Span::SessionSave);
        record::period_began_at(crossing.began_ns());
        drop(crossing);
        drop(span(Span::SettingsQuery));
        assert_eq!(span_count(Span::SessionSave), 0);
        assert_eq!(
            span_count(Span::SettingsQuery),
            1,
            "a span begun after it counts"
        );
    }

    #[test]
    fn a_keystroke_begun_on_the_clock_reading_a_period_starts_at_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        let _clock = record::freeze_clock(1_000_000);
        keystroke_began();
        record::period_began_at(record::keystroke_began_ns());
        keystroke_handled(Some("workspace::NewTab"));
        assert_eq!(span_count(Span::KeyAction), 0);
        keystroke_began();
        keystroke_handled(Some("workspace::NewTab"));
        assert_eq!(span_count(Span::KeyAction), 1);
    }

    #[test]
    fn a_window_open_begun_on_the_clock_reading_a_period_starts_at_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        let clock = record::freeze_clock(1_000_000);
        let opening = window_opening(FrameSlot::Settings);
        record::period_began_at(opening.began_ns());
        opening.opened(77);
        frame(FrameSlot::Settings, 77, clock.now(), [1, 1, 1]);
        assert_eq!(span_count(Span::OpenSettingsWindow), 0, "window open");
        assert_eq!(span_count(Span::FirstFrameSettings), 0, "first frame");
    }

    #[test]
    fn input_noted_on_the_clock_reading_a_period_starts_at_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        let clock = record::freeze_clock(1_000_000);
        let input_to_frame = || {
            report::totals().frames[FrameSlot::Main as usize][FrameMetric::InputToFrame as usize]
                .count
        };
        note_input(FrameSlot::Main, 5);
        record::period_began_at(record::pending_input_ns(5));
        frame(FrameSlot::Main, 5, clock.now(), [1, 1, 1]);
        assert_eq!(input_to_frame(), 0);
        let at = clock.advance(Duration::from_millis(5));
        note_input(FrameSlot::Main, 5);
        frame(FrameSlot::Main, 5, at, [1, 1, 1]);
        assert_eq!(input_to_frame(), 1);
        let at = clock.advance(Duration::from_millis(5));
        note_input(FrameSlot::Main, 5);
        record::period_began_at(now_ns());
        note_input(FrameSlot::Main, 5);
        frame(FrameSlot::Main, 5, at, [1, 1, 1]);
        assert_eq!(
            input_to_frame(),
            2,
            "input still pending from the earlier period doesn't hide the first one in this period"
        );
    }

    #[test]
    fn a_main_thread_turn_begun_on_the_clock_reading_a_period_starts_at_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        let busy_since = now_ns();
        record::main_busy_began(busy_since);
        record::period_began_at(busy_since);
        record::main_busy_ended(busy_since + 450_000_000);
        assert_eq!(span_count(Span::MainBusy), 0, "main-thread turn");
        assert_eq!(report::totals().stalls, [0; 6], "its stall");
        assert!(
            record::take_queued_hangs().is_empty(),
            "its freeze event belongs to the earlier period"
        );
        assert_eq!(recent_hangs().len(), 1, "the stall is still a recent hang");
    }

    #[test]
    fn a_main_thread_turn_whose_clock_reading_races_a_period_change_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        let busy_since = record::main_busy_began_while_a_period_begins();
        record::main_busy_ended(busy_since + 450_000_000);
        assert_eq!(span_count(Span::MainBusy), 0, "main-thread turn");
        assert_eq!(report::totals().stalls, [0; 6], "its stall");
        assert!(record::take_queued_hangs().is_empty());
    }

    #[test]
    fn a_slow_span_whose_stall_callback_crosses_a_period_change_stays_out_of_the_new_period() {
        fn rotate_period() -> &'static str {
            record::begin_period(|| ());
            "rotate"
        }

        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        set_action_in_flight(rotate_period);
        let slow = span(Span::SessionSave);
        slow.end_after(Duration::from_millis(450));
        assert_eq!(span_count(Span::SessionSave), 0, "slow span");
        assert!(
            record::take_queued_hangs().is_empty(),
            "freeze event after rotation belongs to the earlier period"
        );
        assert_eq!(recent_hangs().len(), 1, "the stall is still a recent hang");
    }

    #[test]
    fn native_input_first_frames_and_stalls_that_began_before_a_period_change_stay_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        let clock = record::freeze_clock(1_000_000);
        let started = clock.now();
        let mut telemetry = report::Telemetry::new(started);
        assert!(
            telemetry
                .tick(Some("a"), started, TELEMETRY_INTERVAL)
                .is_empty()
        );
        let opening = window_opening(FrameSlot::Main);
        let before = clock.now();
        let changed = started + TELEMETRY_INTERVAL;
        assert!(
            telemetry
                .tick(Some("b"), changed, TELEMETRY_INTERVAL)
                .is_empty()
        );
        let after = clock.advance(Duration::from_millis(1));
        record::period_began_at(record::ns_at(before) + 1);
        opening.opened(41);
        record_input_latency(
            FrameSlot::Main,
            &InputLatency {
                kind: InputKind::Scroll,
                event_time: before,
                presented_time: after,
                late: Some(true),
            },
        );
        record::record_frame(FrameSlot::Main, 41, &drawn(after, [1, 1, 1], 1), 0);
        record::note_stall(record::ns_at(before), 900_000, "sync.cycle");
        record::main_busy_began(record::ns_at(before));
        record::main_busy_ended(now_ns());
        drop(span(Span::SettingsQuery));
        let events = telemetry.tick(Some("b"), changed + TELEMETRY_INTERVAL, TELEMETRY_INTERVAL);
        let (_, perf) = events
            .iter()
            .find(|(name, _)| *name == "perf_gpui")
            .expect("perf");
        assert!(perf.get("input_main_scroll_count").is_none());
        assert!(perf.get("input_main_scroll_late").is_none());
        assert!(!perf.keys().any(|key| key.contains("first_frame")));
        assert!(perf.get("main_busy_count").is_none());
        for name in record::STALL_NAMES {
            assert_eq!(perf[&format!("main_stall_{name}")], 0, "{name}");
        }
        assert_eq!(perf["main_stall_longest_ms"], 0);
    }

    #[test]
    fn a_frame_drawn_before_a_period_change_and_presented_after_stays_out_of_it() {
        let _guard = lock();
        record::reset_for_tests();
        let clock = record::freeze_clock(1_000_000);
        let started = clock.now();
        let mut telemetry = report::Telemetry::new(started);
        assert!(
            telemetry
                .tick(Some("a"), started, TELEMETRY_INTERVAL)
                .is_empty()
        );
        let before = clock.now();
        let changed = started + TELEMETRY_INTERVAL;
        assert!(
            telemetry
                .tick(Some("b"), changed, TELEMETRY_INTERVAL)
                .is_empty()
        );
        clock.advance(Duration::from_millis(1));
        record::period_began_at(record::ns_at(before) + 1);
        let mut window = WindowFrames::new(FrameSlot::Main, 43);
        window.presented(&drawn(before, [30, 1, 1], 40));
        let events = telemetry.tick(Some("b"), changed + TELEMETRY_INTERVAL, TELEMETRY_INTERVAL);
        let (_, perf) = events
            .iter()
            .find(|(name, _)| *name == "perf_gpui")
            .expect("perf");
        assert!(
            !perf.keys().any(|key| key.starts_with("frame_main")),
            "a frame begun under the earlier period landed in the new one: {perf:?}"
        );
    }

    #[test]
    fn a_period_change_between_ticks_starts_a_new_baseline() {
        let _guard = lock();
        record::reset_for_tests();
        let started = Instant::now();
        let mut telemetry = report::Telemetry::new(started);
        assert!(
            telemetry
                .tick(Some("a"), started, TELEMETRY_INTERVAL)
                .is_empty()
        );
        record(Span::SettingsQuery, Duration::from_millis(12));
        record::note_stall(record::ns_at(started) + 1, 900_000, "sync.cycle");
        let changed = started + TELEMETRY_INTERVAL;
        assert!(
            telemetry
                .tick(Some("b"), changed, TELEMETRY_INTERVAL)
                .is_empty(),
            "nothing gathered under the earlier period is sent under the new one"
        );
        drop(span(Span::SessionSave));
        record::note_stall(record::ns_at(changed) + 1, 300_000, "session.save");
        let sent = Arc::new(Mutex::new(
            Vec::<(&'static str, Map<String, Value>, String)>::new(),
        ));
        let seen = sent.clone();
        set_telemetry(
            Arc::new(|| Some("b".to_owned())),
            Arc::new(move |name, fields, epoch| {
                seen.lock().unwrap().push((name, fields, epoch.to_owned()))
            }),
        );
        assert_eq!(
            send_telemetry(
                &mut telemetry,
                changed + TELEMETRY_INTERVAL,
                TELEMETRY_INTERVAL
            ),
            1
        );
        let sent = sent.lock().unwrap();
        let (name, perf, epoch) = &sent[0];
        assert_eq!((*name, epoch.as_str()), ("perf_gpui", "b"));
        assert!(perf.get("settings_query_count").is_none());
        assert_eq!(perf["session_save_count"], 1);
        assert_eq!(perf["main_stall_250_500ms"], 1);
        assert_eq!(perf["main_stall_500ms_1s"], 0);
        assert_eq!(perf["main_stall_longest_ms"], 300);
        *TELEMETRY.lock().unwrap() = None;
    }

    #[test]
    fn telemetry_carries_numbers_and_known_names_only() {
        let _guard = lock();
        record::reset_for_tests();
        let before = report::totals();
        record(Span::SettingsQuery, Duration::from_millis(12));
        frame(FrameSlot::Main, 3, Instant::now(), [3, 2, 1]);
        let event_time = Instant::now();
        for ms in [9, 21, 120] {
            record_input_latency(
                FrameSlot::Settings,
                &InputLatency {
                    kind: InputKind::Momentum,
                    event_time,
                    presented_time: event_time + Duration::from_millis(ms),
                    late: Some(ms > 100),
                },
            );
        }
        let after = report::totals();
        let fields = report::perf_event(&before, &after, TELEMETRY_INTERVAL);
        assert_eq!(fields["input_settings_momentum_count"], 3);
        assert_eq!(fields["input_settings_momentum_late"], 1);
        assert_eq!(fields["input_settings_momentum_under_17ms"], 1);
        assert_eq!(fields["input_settings_momentum_17_33ms"], 1);
        assert_eq!(fields["input_settings_momentum_over_100ms"], 1);
        assert!(fields.get("input_settings_momentum_p50_ms").is_none());
        assert!(fields.get("input_main_scroll_count").is_none());
        assert_eq!(fields["frame_main_draw_count"], 1);
        assert_eq!(fields["frame_main_draw_max_ms"], 6.0);
        assert_eq!(fields["settings_query_count"], 1);
        assert_eq!(fields["settings_query_max_ms"], 12.0);
        assert_eq!(fields["frame_main_frames"], 1);
        assert_eq!(fields["frame_main_layout_max_ms"], 3.0);
        assert_eq!(fields["interval_s"], 3_600);
        for (key, value) in &fields {
            assert!(value.is_number(), "{key} is a number");
            assert!(
                key.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            );
        }
    }

    #[test]
    fn the_snapshot_has_a_stable_shape() {
        let _guard = lock();
        record::reset_for_tests();
        record(Span::ControlRequest, Duration::from_millis(2));
        let snapshot = snapshot_json();
        for key in [
            "enabled",
            "mode",
            "spans",
            "frames",
            "main_thread",
            "hangs",
            "actions",
            "trace",
            "memory_bytes",
            "strict",
            "input_latency",
        ] {
            assert!(snapshot.get(key).is_some(), "{key}");
        }
        assert_eq!(snapshot["spans"].as_object().unwrap().len(), Span::COUNT);
        assert_eq!(snapshot["spans"]["control.request"]["count"], 1);
        for field in [
            "count", "mean_ms", "p50_ms", "p90_ms", "p99_ms", "max_ms", "total_ms",
        ] {
            assert!(
                snapshot["spans"]["omnibox.query"][field].is_number(),
                "{field}"
            );
        }
        assert_eq!(
            snapshot["frames"].as_object().unwrap().len(),
            FrameSlot::COUNT
        );
        assert!(snapshot["frames"]["settings"]["input_to_frame"]["p99_ms"].is_number());
        assert!(snapshot["frames"]["main"]["handoff"]["p99_ms"].is_number());
        for slot in FrameSlot::ALL {
            for kind in InputKind::ALL {
                let entry = &snapshot["input_latency"][slot.name()][kind.name()];
                assert!(
                    entry["p99_ms"].is_number(),
                    "{}.{}",
                    slot.name(),
                    kind.name()
                );
                assert!(entry["late"].is_u64());
            }
        }
        assert!(snapshot["main_thread"]["stalls"]["over_10s"].is_number());
    }

    #[test]
    fn profiling_memory_stays_far_under_a_megabyte() {
        assert!(static_bytes() < 64 * 1024, "{}", static_bytes());
        let ring = trace::CAPACITY * std::mem::size_of::<trace::Event>();
        assert!(ring < 1024 * 1024, "{ring}");
    }

    #[test]
    fn the_summary_names_the_slow_parts() {
        let _guard = lock();
        record::reset_for_tests();
        let before = report::totals();
        record(Span::SessionRestore, Duration::from_millis(80));
        frame(FrameSlot::Settings, 5, Instant::now(), [30, 2, 1]);
        let event_time = Instant::now();
        record_input_latency(
            FrameSlot::Main,
            &InputLatency {
                kind: InputKind::Scroll,
                event_time,
                presented_time: event_time + Duration::from_millis(25),
                late: Some(true),
            },
        );
        let text = report::summary_text(Some(&before), &report::totals(), 5);
        assert!(text.contains("frames settings: 1 drawn, 1 late"), "{text}");
        assert!(text.contains("input to present main scroll"), "{text}");
        assert!(text.contains("1 late"), "{text}");
        assert!(text.contains("session.restore"), "{text}");
    }

    #[test]
    fn reset_for_tests_clears_culprit_and_other_leaked_globals() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        record::main_busy_began(now_ns());
        let slow = span(Span::SessionSave);
        slow.end_after(Duration::from_millis(450));
        keystroke_began();
        keystroke_handled(Some("leaked::Action"));
        keystroke_began();
        let leaked_open = window_opening(FrameSlot::Main);
        leaked_open.opened(99);
        std::mem::forget(span(Span::SyncCycle));
        assert!(record::has_culprit());

        record::reset_for_tests();

        assert!(!record::has_culprit());
        assert_eq!(current_span(), None);
        assert_eq!(main_busy_for(), None);
        assert!(actions().is_empty());
        assert!(!record::on_main());
        keystroke_handled(Some("after::Reset"));
        assert_eq!(report::totals().spans[Span::KeyAction as usize].count, 0);
        frame(FrameSlot::Main, 99, Instant::now(), [1, 1, 1]);
        assert_eq!(
            report::totals().spans[Span::FirstFrameMain as usize].count,
            0
        );

        mark_main_thread();
        record::main_busy_began(now_ns());
        record(Span::SessionSave, Duration::from_millis(30));
        record(Span::OmniboxQuery, Duration::from_millis(300));
        record::main_busy_ended(now_ns() + 450_000_000);
        let hangs = recent_hangs();
        assert_eq!(hangs.len(), 1);
        assert_eq!(hangs[0].culprit, "omnibox.query");
    }

    #[test]
    fn a_slow_span_before_reset_never_leaks_its_culprit_into_the_next_turn() {
        let _guard = lock();
        record::reset_for_tests();
        mark_main_thread();
        let slow = span(Span::SessionSave);
        slow.end_after(Duration::from_millis(450));
        assert!(record::has_culprit());

        record::reset_for_tests();
        assert!(!record::has_culprit());
        mark_main_thread();
        record::main_busy_began(now_ns());
        record(Span::SessionSave, Duration::from_millis(30));
        record(Span::OmniboxQuery, Duration::from_millis(300));
        record::main_busy_ended(now_ns() + 450_000_000);
        let hangs = recent_hangs();
        assert_eq!(hangs.len(), 1);
        assert_eq!(hangs[0].culprit, "omnibox.query");
    }
}

#[cfg(test)]
mod overhead {
    use super::*;

    #[test]
    #[ignore = "@mantrakp04 until 2027-02-28: opt-in timing measurement, cargo test --release -p ardia-profile -- --ignored --nocapture, #4901"]
    fn per_frame_and_per_span_cost() {
        let _guard = tests::GLOBALS.lock().unwrap_or_else(|e| e.into_inner());
        mark_main_thread();
        const ROUNDS: u32 = 2_000_000;
        let clock = Instant::now();
        for _ in 0..ROUNDS {
            std::hint::black_box(Instant::now());
        }
        let clock_ns = clock.elapsed().as_nanos() as f64 / f64::from(ROUNDS);
        let spans = Instant::now();
        for _ in 0..ROUNDS {
            let guard = span(std::hint::black_box(Span::OmniboxQuery));
            drop(guard);
        }
        let span_ns = spans.elapsed().as_nanos() as f64 / f64::from(ROUNDS);
        let mut windows: Vec<WindowFrames> = (1..=3)
            .map(|window| WindowFrames::new(FrameSlot::Main, window))
            .collect();
        let frames = Instant::now();
        for n in 0..ROUNDS {
            let draw_start = Instant::now();
            let draw_end = Instant::now();
            let frame = PresentedFrame {
                draw_start,
                layout_start: draw_start,
                layout: Duration::from_micros(400),
                prepaint: Duration::from_micros(300),
                paint: Duration::from_micros(200),
                draw_end,
                submitted_at: Instant::now(),
                target_presented_at: Some(draw_start + Duration::from_micros(8_333)),
            };
            windows[std::hint::black_box(n as usize % 3)].presented(&frame);
        }
        let frame_ns = frames.elapsed().as_nanos() as f64 / f64::from(ROUNDS);
        let event_time = Instant::now();
        let inputs = Instant::now();
        for n in 0..ROUNDS {
            record_input_latency(
                FrameSlot::Main,
                &InputLatency {
                    kind: InputKind::Scroll,
                    event_time,
                    presented_time: event_time + Duration::from_micros(u64::from(n % 40_000)),
                    late: Some(n % 7 == 0),
                },
            );
        }
        let input_ns = inputs.elapsed().as_nanos() as f64 / f64::from(ROUNDS);
        println!("input latency sample {input_ns:.1} ns");
        println!(
            "Instant::now {clock_ns:.1} ns, span {span_ns:.1} ns, frame bookkeeping {frame_ns:.1} ns ({:.4}% of a 16.67 ms frame), static memory {} bytes",
            frame_ns / 16_666_667.0 * 100.0,
            static_bytes()
        );
    }
}
