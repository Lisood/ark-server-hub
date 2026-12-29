//! The window is redrawn when something it shows has changed, not on a timer. With no graphics
//! card Windows draws every frame on the CPU, so a window redrawn every second or two costs a
//! server a steady share of it even when nothing is happening.

use crate::engine::{lock, Engine};
use eframe::egui;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// How often the watcher looks, and how often job progress moves on screen. Otherwise every 500 ms,
/// to reduce idle redraws.
const LOOK: Duration = Duration::from_millis(250);
const LOOK_IDLE: Duration = Duration::from_millis(500);
/// Per-server CPU and memory figures change on every sample, so with software drawing they are
/// redrawn for at most this often; anything else that changes still shows the newest figures.
const FIGURES_SOFTWARE: Duration = Duration::from_secs(10);

/// What the window shows that changes by itself. Nothing else that changes is worth a frame.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Shown {
    /// The server whose console lines are on screen.
    pub console: Option<usize>,
    /// The server whose counted log events are on screen, in their pop-up.
    pub events: Option<usize>,
    pub figures: Figures,
    /// Whether the CLI and MCP status and activity are on screen.
    pub tools: bool,
}

/// Whose CPU and memory figures are on screen.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub enum Figures {
    #[default]
    None,
    Every,
    One(usize),
}

static SHOWN: Mutex<Shown> = Mutex::new(Shown {
    console: None,
    events: None,
    figures: Figures::None,
    tools: false,
});
static WINDOW: std::sync::OnceLock<egui::Context> = std::sync::OnceLock::new();

/// For a page's own background work: asks for a frame once its result is ready.
pub fn wake() {
    if let Some(ctx) = WINDOW.get() {
        ctx.request_repaint();
    }
}

pub fn showing(shown: Shown) {
    *lock(&SHOWN) = shown;
}

/// Starts the watcher, which asks for a frame whenever what the window shows has changed.
pub fn watch(engine: Arc<Engine>, ctx: egui::Context) {
    let _ = WINDOW.set(ctx.clone());
    let _ = std::thread::Builder::new().name("redraw".into()).spawn(move || {
        let mut watcher = Watcher::default();
        loop {
            let busy = engine.live().iter().any(|l| l.job.is_some());
            std::thread::sleep(super::theme::no_faster(if busy { LOOK } else { LOOK_IDLE }));
            let every = if super::theme::software() {
                FIGURES_SOFTWARE
            } else {
                Duration::ZERO
            };
            // Times on screen ("in 12 min", uptime, the title clock) are in whole minutes.
            let minute = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                / 60;
            let shown = *lock(&SHOWN);
            if watcher.look(&engine, shown, minute, every) {
                ctx.request_repaint();
            }
        }
    });
}

/// What the watcher last saw.
#[derive(Default)]
struct Watcher {
    print: u64,
    figures: u64,
    /// Whose figures those are, and when they were taken.
    figures_of: Option<(Figures, Instant)>,
}

impl Watcher {
    /// Whether what is shown has changed since the last look. The figures are compared at most once in `every`.
    fn look(&mut self, engine: &Engine, shown: Shown, minute: u64, every: Duration) -> bool {
        let same_view = self.figures_of.filter(|(of, _)| *of == shown.figures);
        if same_view.is_none_or(|(_, at)| at.elapsed() >= every) {
            let figures = figures_print(engine, shown.figures);
            // Another page was opened, which drew it with the newest figures already.
            if same_view.is_none() {
                self.print ^= self.figures ^ figures;
            }
            (self.figures, self.figures_of) = (figures, Some((shown.figures, Instant::now())));
        }
        let print = shown_print(engine, shown, minute) ^ self.figures;
        std::mem::replace(&mut self.print, print) != print
    }
}

/// CPU and memory of the servers whose figures are on screen, as the pages show them.
fn figures_print(engine: &Engine, figures: Figures) -> u64 {
    let mut h = DefaultHasher::new();
    if figures != Figures::None {
        engine.start_wait_reason().hash(&mut h);
    }
    for (index, l) in engine.live().iter().enumerate() {
        if figures == Figures::Every || figures == Figures::One(index) {
            (super::theme::cpu_text(l.cpu), crate::process::format_bytes(l.memory)).hash(&mut h);
        }
    }
    h.finish()
}

/// Everything else the window shows that can change without anyone touching it.
fn shown_print(engine: &Engine, shown: Shown, minute: u64) -> u64 {
    let mut h = DefaultHasher::new();
    (minute, lock(&engine.notices).background_broken).hash(&mut h);
    for job in lock(&engine.queue).iter() {
        (job.index(), job.action()).hash(&mut h);
    }
    lock(&engine.tools).clients.len().hash(&mut h);
    if shown.tools {
        engine.tools_seen.load(Ordering::Relaxed).hash(&mut h);
    }
    for (index, l) in engine.live().iter().enumerate() {
        (
            format!("{:?}", l.state),
            l.console_down,
            l.countdown,
            (l.backing_up, l.backup_waiting.is_some()),
            l.update_available,
            &l.api_latest,
            &l.api_problem,
            l.api_mode,
            &l.api_warning,
            l.not_responding,
            l.start_retry.is_some(),
            l.bulk_restart.is_some(),
        )
            .hash(&mut h);
        (
            &l.dynamic_status,
            l.dynamic_fetches,
            l.dynamic_refreshing,
            l.listing_checking,
            l.listing_checked.is_some(),
            format!("{:?}", l.listing),
            &l.listing_unknown,
        )
            .hash(&mut h);
        (l.dynamic_delivery.generation(), &l.dynamic_baseline_problem).hash(&mut h);
        l.next_restart.map(|at| at.timestamp()).hash(&mut h);
        l.players.iter().for_each(|p| (&p.id, &p.profile, &p.name).hash(&mut h));
        if let Some(job) = &l.job {
            (
                &job.phase,
                job.percent.map(|p| p.round() as i64),
                job.done,
                job.total,
                job.bytes_per_second as u64 >> 16,
            )
                .hash(&mut h);
        }
        if shown.console == Some(index) {
            (l.log.len(), l.log.back(), l.chat.len(), l.chat.back()).hash(&mut h);
        }
        if shown.events == Some(index) {
            l.event_counts.hash(&mut h);
        }
    }
    (
        lock(&engine.toasts).len(),
        lock(&engine.notices).seen(),
        lock(&engine.no_rcon).is_some(),
        lock(&engine.update_all_ask).len(),
        &*lock(&engine.bot_status),
        &*lock(&engine.public_ip),
    )
        .hash(&mut h);
    // Hash separately, in check order. A new result can replace an existing offer.
    lock(&engine.app_checks).status.hash(&mut h);
    (
        lock(&engine.app_update).is_some(),
        lock(&engine.missing_certs).len(),
        lock(&engine.pending_restarts).len(),
        lock(&engine.restart_hold).is_some(),
        &*lock(&engine.eos_test),
    )
        .hash(&mut h);
    // Ban list names, looked up one by one.
    lock(&engine.eos_names).values().filter(|name| name.is_some()).count().hash(&mut h);
    h.finish()
}

/// With ARK_HUB_FRAME_LOG=1, writes each frame to hub.log: what asked for it and how long the
/// last one took, to find what keeps an idle window drawing. Frames are rare now, so it's one line each.
pub fn note_frame(ctx: &egui::Context, last_cpu: Option<f32>) {
    if !frame_log() {
        return;
    }
    let causes: Vec<String> = ctx.repaint_causes().iter().map(ToString::to_string).collect();
    let input = ctx.input(|i| i.events.len());
    let last = last_cpu.map_or_else(|| "?".into(), |s| format!("{:.0} ms", s * 1000.0));
    crate::engine::write_app_log_as(
        crate::engine::LogLevel::Debug,
        "frames",
        &format!(
            "frame {}: last took {last}; {input} input events; asked by {}",
            ctx.cumulative_frame_nr(),
            causes.join(", ")
        ),
    );
}

static SETUP: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Names the software drawing setup in use, for the bench's line.
pub fn set_setup(setup: String) {
    let _ = SETUP.set(setup);
}

/// The window settles for this long before the bench counts.
const BENCH_WARM_UP: Duration = Duration::from_secs(2);
const BENCH_LENGTH: Duration = Duration::from_secs(10);

struct Bench {
    start: Option<Instant>,
    last: Option<Instant>,
    gaps: Vec<Duration>,
    done: bool,
}

/// With ARK_HUB_FRAME_BENCH set, the window draws flat out for 10 s on the page that is open, then
/// logs the real frame rate and the wall-clock time between frames, and goes back to normal.
pub fn bench(ctx: &egui::Context) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static STATE: std::sync::Mutex<Bench> = std::sync::Mutex::new(Bench {
        start: None,
        last: None,
        gaps: Vec::new(),
        done: false,
    });
    if !*ON.get_or_init(|| std::env::var_os("ARK_HUB_FRAME_BENCH").is_some()) {
        return;
    }
    let mut state = lock(&STATE);
    if state.done {
        return;
    }
    let now = Instant::now();
    let start = *state.start.get_or_insert(now);
    if now - start >= BENCH_WARM_UP {
        if let Some(last) = state.last {
            state.gaps.push(now - last);
        }
        state.last = Some(now);
    }
    if state.gaps.iter().sum::<Duration>() < BENCH_LENGTH {
        ctx.request_repaint();
        return;
    }
    state.done = true;
    let setup = SETUP.get().map_or("a graphics card", String::as_str);
    crate::engine::write_app_log(
        "frames",
        &format!(
            "Frame bench ({setup}): {}; {} threads.",
            bench_summary(&state.gaps),
            crate::process::thread_count()
        ),
    );
}

/// Frames, frames per second and milliseconds per frame, from the time between frames.
fn bench_summary(gaps: &[Duration]) -> String {
    let mut ms: Vec<f64> = gaps.iter().map(|gap| gap.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    let total: f64 = ms.iter().sum();
    let mean = total / ms.len().max(1) as f64;
    let median = ms.get(ms.len() / 2).copied().unwrap_or_default();
    let slowest = ms.last().copied().unwrap_or_default();
    format!(
        "{} frames in {:.1} s, {:.1} fps, {mean:.1} ms per frame (median {median:.1}, slowest {slowest:.1})",
        ms.len(),
        total / 1000.0,
        ms.len() as f64 * 1000.0 / total.max(1.0)
    )
}

pub fn frame_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ARK_HUB_FRAME_LOG").is_ok_and(|value| value == "1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Server};
    use crate::engine::State;

    fn eleven() -> Arc<Engine> {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default(); 11],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        for l in engine.live().iter_mut() {
            (l.state, l.memory, l.cpu) = (State::Running, 14 << 30, 3.2);
        }
        engine
    }

    /// How many frames `looks` of the watcher ask for, each after `between`.
    fn frames(engine: &Engine, shown: Shown, looks: u64, mut between: impl FnMut(u64)) -> usize {
        let mut watcher = Watcher::default();
        watcher.look(engine, shown, 7, Duration::ZERO);
        (0..looks)
            .filter(|n| {
                between(*n);
                watcher.look(engine, shown, 7, Duration::ZERO)
            })
            .count()
    }

    const HOME: Shown = Shown {
        figures: Figures::Every,
        ..OTHER
    };
    const OVERVIEW: Shown = Shown {
        figures: Figures::One(0),
        ..OTHER
    };
    const OTHER: Shown = Shown {
        console: None,
        events: None,
        figures: Figures::None,
        tools: false,
    };
    const CONSOLE: Shown = Shown { console: Some(0), ..OTHER };

    #[test]
    fn idle_windows_follow_queue_changes_without_constant_redraws() {
        let engine = eleven();
        engine.live()[0].state = State::Stopped;
        for page in [HOME, OVERVIEW] {
            assert_eq!(
                frames(&engine, page, 10, |n| match n {
                    0 => lock(&engine.queue).push_back(crate::engine::Queued::Start(0)),
                    5 => lock(&engine.queue).clear(),
                    _ => {}
                }),
                2
            );
        }
    }

    #[test]
    fn home_redraws_when_the_displayed_startup_headroom_changes() {
        let engine = eleven();
        engine.live()[0].state = State::Stopped;
        lock(&engine.queue).push_back(crate::engine::Queued::Start(0));
        let pressure = |n| engine.start_available.store((2 << 30) + n, Ordering::Relaxed);
        assert_eq!(frames(&engine, HOME, 10, pressure), 1, "only the displayed precision matters");
        assert_eq!(
            frames(&engine, HOME, 1, |_| engine.start_available.store(4 << 30, Ordering::Relaxed)),
            1
        );
        assert_eq!(frames(&engine, OTHER, 10, pressure), 0);
    }

    #[test]
    fn tool_activity_draws_only_the_tab_and_client_count_draws_everywhere() {
        let engine = eleven();
        let tools = Shown { tools: true, ..OTHER };
        assert_eq!(frames(&engine, tools, 20, |_| {}), 0);
        let request = |_| {
            engine.tools_seen.fetch_add(1, Ordering::Relaxed);
        };
        assert_eq!(frames(&engine, tools, 10, request), 10);
        assert_eq!(frames(&engine, HOME, 10, request), 0);
        let connect = |_| lock(&engine.tools).clients.push("Cursor".into());
        assert_eq!(frames(&engine, HOME, 2, connect), 2);
        assert_eq!(
            frames(&engine, tools, 2, |_| {
                lock(&engine.tools).clients.pop();
            }),
            2
        );
    }

    #[test]
    fn figures_that_look_the_same_draw_nothing() {
        let engine = eleven();
        let wobble = |n: u64| {
            engine
                .live()
                .iter_mut()
                .for_each(|l| (l.memory, l.cpu) = ((14 << 30) + (n % 5) * (3 << 20), 3.2 + (n % 3) as f32 * 0.05))
        };
        for shown in [HOME, OVERVIEW, CONSOLE, OTHER] {
            assert_eq!(frames(&engine, shown, 50, wobble), 0, "{shown:?} shows 14.0 GB and 3% throughout");
        }
        let grow = |n: u64| engine.live().iter_mut().for_each(|l| l.memory = (15 + n) << 30);
        assert_eq!(frames(&engine, HOME, 20, grow), 20, "a figure that looks different is drawn");
        assert_eq!(frames(&engine, OVERVIEW, 20, grow), 20);
        assert_eq!(frames(&engine, OTHER, 20, grow), 0, "a page with no figures is left alone");
        let another = |n: u64| engine.live()[4].memory = (40 + n) << 30;
        assert_eq!(
            frames(&engine, OVERVIEW, 20, another),
            0,
            "another server's aren't on this one's Overview"
        );
        assert_eq!(frames(&engine, HOME, 20, another), 20);
        let cpu = |n: u64| engine.live()[0].cpu = n as f32;
        assert_eq!(frames(&engine, OVERVIEW, 20, cpu), 20);
        let low_load = [0.0, 0.2, 0.8, 1.0];
        assert_eq!(
            frames(&engine, OVERVIEW, 4, |n| engine.live()[0].cpu = low_load[n as usize]),
            3,
            "from 19% to zero, under one percent and one percent"
        );
    }

    #[test]
    fn console_lines_draw_only_the_console() {
        let engine = eleven();
        let line = |n: u64| engine.live()[0].note(format!("line {n}"));
        assert_eq!(frames(&engine, CONSOLE, 30, line), 30);
        for shown in [HOME, OVERVIEW, OTHER] {
            assert_eq!(frames(&engine, shown, 30, line), 0, "{shown:?}");
        }
        let counted = |n: u64| engine.live()[0].event_counts[0] = n as _;
        assert_eq!(
            frames(&engine, Shown { events: Some(0), ..OTHER }, 30, |n| counted(n + 1)),
            30,
            "the events pop-up stays live"
        );
    }

    #[test]
    fn opening_another_page_is_no_change_but_a_state_is() {
        let engine = eleven();
        let mut watcher = Watcher::default();
        watcher.look(&engine, OTHER, 7, Duration::ZERO);
        assert!(
            !watcher.look(&engine, HOME, 7, Duration::from_secs(60)),
            "the page was just drawn with these"
        );
        engine.live()[3].state = State::Stopped;
        assert!(
            watcher.look(&engine, OVERVIEW, 7, Duration::from_secs(60)),
            "a change between the frame and the look isn't lost"
        );
        assert!(watcher.look(&engine, OVERVIEW, 8, Duration::from_secs(60)), "the minute");
        assert!(!watcher.look(&engine, OVERVIEW, 8, Duration::from_secs(60)));
    }

    #[test]
    fn api_status_changes_wake_the_idle_window() {
        let engine = eleven();
        let mut watcher = Watcher::default();
        watcher.look(&engine, OVERVIEW, 7, Duration::ZERO);
        engine.live()[0].api_warning = Some("Cache unavailable".into());
        assert!(watcher.look(&engine, OVERVIEW, 7, Duration::from_secs(1)));
        engine.live()[0].api_warning = None;
        assert!(watcher.look(&engine, OVERVIEW, 7, Duration::from_secs(2)));
        engine.live()[0].api_mode = crate::engine::ApiMode::Bypassed;
        assert!(watcher.look(&engine, OVERVIEW, 7, Duration::from_secs(3)));
    }

    #[test]
    fn the_bench_reports_frames_per_second_and_time_per_frame() {
        let gaps = [10, 20, 30, 40].map(std::time::Duration::from_millis);
        assert_eq!(
            super::bench_summary(&gaps),
            "4 frames in 0.1 s, 40.0 fps, 25.0 ms per frame (median 30.0, slowest 40.0)"
        );
    }
}
