//! Why a stopped server went down, kept in the settings file so it can still be told after this app was closed: it
//! went down by itself, or this app closed between stopping it and starting it again. Nothing starts a server
//! because of it.
use super::*;
use crate::config::DownMark;

/// A plan with nothing left going on for this long is over, whichever way it ended.
const PLAN_OVER: Duration = Duration::from_secs(3);

/// Which run of the server a kept mark is about.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DownRun {
    run: u64,
    /// Marked since this app opened. A plan marked before that can't be going on any more.
    here: bool,
    /// Since when the server has looked done with it.
    since: Option<Instant>,
}

impl DownRun {
    pub(crate) fn here(run: u64) -> Self {
        Self {
            run,
            here: true,
            since: None,
        }
    }

    pub(crate) fn before(run: u64) -> Self {
        Self {
            here: false,
            ..Self::here(run)
        }
    }

    /// Whether this app closed or crashed since the mark was made.
    pub(crate) fn earlier(self) -> bool {
        !self.here
    }

    /// Whether a check may show the mark: a restart still under way is no trouble.
    pub(crate) fn tells(self, mark: &DownMark) -> bool {
        !mark.planned || !self.here
    }
}

#[derive(Debug, PartialEq)]
enum Next {
    Keep,
    Over,
    Tell,
}

/// What becomes of a server's mark now. `queued` says whether anything still waits its turn for it.
fn next(entry: &mut Live, mark: &DownMark, auto_start: bool, queued: bool, now: Instant) -> Next {
    let mut down = entry.down.unwrap_or(DownRun::before(entry.run_generation));
    let up = entry.process.is_some();
    let done = if up && (entry.run_generation != down.run || !mark.planned) {
        return Next::Over;
    } else if !mark.planned {
        None
    } else if down.here {
        let going_on = queued
            || entry.launching
            || entry.after_stop
            || entry.plugin_maintenance
            || entry.stop_after.is_some()
            || entry.start_waits()
            || !matches!(entry.state, State::Stopped | State::Starting | State::Running);
        // Force stopped, nothing follows any more, so there is no next step to wait for.
        let wait = if entry.cancel.load(Ordering::Relaxed) {
            Duration::ZERO
        } else {
            PLAN_OVER
        };
        (!going_on).then_some(wait)
    } else if entry.stop_after.is_some() {
        return Next::Over;
    } else {
        // It may still be saving and closing, as it was told to just before this app closed.
        up.then_some(GRACEFUL_TIMEOUT)
    };
    down.since = done.map(|_| down.since.unwrap_or(now));
    entry.down = Some(down);
    if done
        .zip(down.since)
        .is_some_and(|(wait, since)| now.saturating_duration_since(since) >= wait)
    {
        return Next::Over;
    }
    let idle = entry.state == State::Stopped && !queued && !entry.after_stop && !entry.start_waits();
    if mark.planned && !down.here && !mark.told && idle && !auto_start {
        return Next::Tell;
    }
    Next::Keep
}

impl Engine {
    /// Takes the marks kept from before this app was opened, once the servers left running were picked up again, so
    /// a run now is no later one. Done before the first checks, or a row already read would come back as news.
    pub(crate) fn know_down_marks(&self) {
        let config = self.config();
        for (server, entry) in config.servers.iter().zip(self.live().iter_mut()) {
            if config.down_marks.contains_key(&server.endpoint) {
                entry.down.get_or_insert(DownRun::before(entry.run_generation));
            }
        }
    }

    /// Keeps on disk that the run is about to be stopped and its server started again. A disk that refuses it
    /// doesn't hold the stop up.
    pub(super) fn mark_restart(&self, run: &RunKey, after: After) {
        if run.endpoint.is_empty() || matches!(after, After::Nothing | After::Update) {
            return;
        }
        if self
            .with_session(run, |entry| entry.down = Some(DownRun::here(run.generation)))
            .is_none()
        {
            return;
        }
        {
            let mut config = self.config();
            config.mark_down(
                &run.endpoint,
                DownMark {
                    at: Local::now().timestamp_millis(),
                    planned: true,
                    update: matches!(after, After::UpdateRestart | After::QueueUpdateRestart | After::ApiUpdateRestart),
                    ..DownMark::default()
                },
            );
            if config.no_save {
                return;
            }
        }
        if let Err(error) = self.try_save() {
            write_app_log(
                &run.name,
                &format!("Could not save a note of this restart. If this app closes before it is over, you won't be told: {error}"),
            );
        }
    }

    /// Lets go of the server's mark once it is over, and tells once of a restart this app's closing cut short.
    pub(crate) fn settle_down_mark(self: &Arc<Self>, index: usize, endpoint: &str, now: Instant) {
        if !self.config().down_marks.contains_key(endpoint) {
            return;
        }
        let queued = self.queue_busy.load(Ordering::Relaxed)
            || lock(&self.queue).iter().any(|queued| queued.index() == index)
            || lock(&self.pending_restarts).contains(&index)
            || lock(&self.turn_stops).contains(endpoint);
        let tell = {
            let mut config = self.config();
            let Some(server) = config.servers.get(index).filter(|server| server.endpoint == endpoint).cloned() else {
                return;
            };
            // Read first, as a write each pass would look like an edit of the settings.
            let Some(mark) = config.down_marks.get(endpoint).cloned() else {
                return;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            match next(entry, &mark, server.auto_start, queued, now) {
                Next::Keep => return,
                Next::Over => {
                    entry.down = None;
                    config.down_marks.remove(endpoint);
                    None
                }
                Next::Tell => {
                    config.down_marks.insert(endpoint.to_owned(), DownMark { told: true, ..mark });
                    let work = if mark.update { "update" } else { "restart" };
                    Some((server, format!("Stopped. Ark Server Hub closed during its {work}.")))
                }
            }
        };
        self.save_soon();
        if let Some((server, text)) = tell {
            write_app_log(&server.name, &text);
            self.alert(&server, Alert::Failed, Some(&text), Tone::Leave);
        }
    }

    /// Forgets why these servers are down, as someone chose to leave them so.
    pub(super) fn forget_down(self: &Arc<Self>, endpoints: &[String]) {
        {
            let mut config = self.config();
            for endpoint in endpoints {
                config.down_marks.remove(endpoint);
            }
        }
        self.save_soon();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(auto_start: bool) -> Arc<Engine> {
        let server = Server {
            name: "Island".into(),
            endpoint: "a".into(),
            auto_start,
            ..Server::default()
        };
        Engine::new(
            Config {
                no_save: true,
                servers: vec![server],
                ..Config::default()
            },
            false,
        )
    }

    fn planned() -> DownMark {
        DownMark {
            at: 1_000,
            planned: true,
            ..DownMark::default()
        }
    }

    #[test]
    fn a_restart_under_way_is_marked_until_nothing_goes_on_any_more() {
        let engine = engine(false);
        let run = {
            let config = engine.config();
            let mut live = engine.live();
            live[0].state = State::Stopping;
            live[0].stop_after = Some(After::Restart);
            RunKey::capture(0, &config.servers[0], &live[0])
        };
        engine.mark_restart(&run, After::Nothing);
        assert!(engine.config().down_marks.is_empty(), "a stop meant to last");
        engine.mark_restart(&run, After::QueueUpdateRestart);
        let mark = engine.config().down_marks["a"].clone();
        assert!(mark.planned && mark.update && !engine.live()[0].down.unwrap().tells(&mark));

        let start = Instant::now();
        let kept = |after: u64| {
            engine.settle_down_mark(0, "a", start + Duration::from_secs(after));
            engine.config().down_marks.contains_key("a")
        };
        engine.live()[0].state = State::Stopped;
        assert!(kept(0) && kept(600), "what follows the stop has yet to begin");
        engine.live()[0].stop_after = None;
        lock(&engine.queue).push_back(Queued::UpdateStart(0, 0));
        assert!(kept(700) && kept(800), "waiting for its turn");
        lock(&engine.queue).clear();
        engine.live()[0].state = State::Updating;
        assert!(kept(900));
        engine.live()[0].state = State::Stopped;
        engine.live()[0].start_retry = Some((1, false));
        assert!(kept(1000), "between its tries");
        engine.live()[0].start_retry = None;
        assert!(kept(1100));
        assert!(!kept(1110), "given up, which was told");
    }

    #[test]
    fn a_forced_stop_lets_go_of_the_mark_at_the_next_look() {
        let engine = engine(false);
        engine.config().down_marks.insert("a".into(), planned());
        engine.live()[0].down = Some(DownRun::here(0));
        let now = Instant::now();
        engine.settle_down_mark(0, "a", now);
        assert!(!engine.config().down_marks.is_empty(), "what follows may still be about to begin");
        engine.live()[0].cancel.store(true, Ordering::Release);
        engine.settle_down_mark(0, "a", now);
        assert!(engine.config().down_marks.is_empty(), "nothing follows it");
    }

    #[test]
    fn a_cut_short_restart_is_told_once_and_goes_with_the_next_run() {
        let engine = engine(false);
        engine.config().down_marks.insert("a".into(), planned());
        let now = Instant::now();
        engine.settle_down_mark(0, "a", now);
        assert!(engine.config().down_marks["a"].told);
        assert_eq!(engine.state_of(0), Some(State::Stopped), "never started by itself");
        assert!(lock(&engine.queue).is_empty());
        engine.settle_down_mark(0, "a", now + Duration::from_secs(3600));
        let mark = engine.config().down_marks["a"].clone();
        assert!(engine.live()[0].down.unwrap().tells(&mark), "still so an hour later");
        {
            let mut live = engine.live();
            live[0].run_generation += 1;
            live[0].process = Process::open(std::process::id());
            live[0].state = State::Running;
        }
        engine.settle_down_mark(0, "a", now + Duration::from_secs(3601));
        assert!(engine.config().down_marks.is_empty(), "it runs again");
    }

    #[test]
    fn a_server_found_still_up_gets_its_time_to_close() {
        let engine = engine(false);
        let now = Instant::now();
        let found = |mark: DownMark| {
            engine.config().down_marks.insert("a".into(), mark);
            let mut live = engine.live();
            live[0].down = None;
            live[0].process = Process::open(std::process::id());
            live[0].state = State::Running;
        };
        let kept = |after: u64| {
            engine.settle_down_mark(0, "a", now + Duration::from_secs(after));
            engine.config().down_marks.contains_key("a")
        };
        found(planned());
        assert!(kept(0) && kept(200));
        assert!(!engine.config().down_marks["a"].told);
        engine.live()[0].process = None;
        engine.live()[0].state = State::Stopped;
        assert!(kept(201) && engine.config().down_marks["a"].told, "it closed after all");

        found(planned());
        assert!(kept(300) && !kept(300 + GRACEFUL_TIMEOUT.as_secs()), "it was never told to close");
        found(planned());
        assert!(kept(1000));
        engine.live()[0].stop_after = Some(After::Nothing);
        assert!(!kept(1001), "someone stops it now");
        found(DownMark::default());
        assert!(!kept(2000), "one that went down by itself and runs again");
    }

    #[test]
    fn a_kept_running_server_is_not_told_of() {
        let engine = engine(true);
        engine.config().down_marks.insert("a".into(), planned());
        engine.settle_down_mark(0, "a", Instant::now());
        assert!(!engine.config().down_marks["a"].told);
    }
}
