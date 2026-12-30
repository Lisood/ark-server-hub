use crate::engine::tests::{bad_toasts, noted as said, within};
use crate::paths::TestDir;

type AfterDequeue = fn(&Arc<Engine>);

#[test]
fn changing_the_update_interval_reschedules_regular_checks_but_keeps_explicit_retries() {
    let engine = two_servers(false);
    let mut server = engine.config().servers[0].clone();
    server.auto_update = true;
    server.update_check_minutes = 1440;
    let mut live = engine.live();
    let entry = &mut live[0];
    let at = Instant::now();
    entry.last_update_check = Some(at);
    assert_eq!(entry.update_check_at(&server), Some(at + Duration::from_secs(86400)));
    server.update_check_minutes = 0;
    assert_eq!(entry.update_check_at(&server), Some(at + BUILD_CHECK));
    server.update_check_minutes = 60;
    assert_eq!(entry.update_check_at(&server), Some(at + Duration::from_secs(3600)));
    server.auto_update = false;
    assert_eq!(entry.update_check_at(&server), Some(at + BUILD_CHECK));
    for seconds in [15, 10800] {
        let retry = at + Duration::from_secs(seconds);
        entry.next_update_check = Some(retry);
        assert_eq!(entry.update_check_at(&server), Some(retry));
    }
}

#[test]
fn deferred_updates_poll_local_capacity_without_repeated_steam_checks() {
    let engine = two_servers(false);
    let mut server = engine.config().servers[0].clone();
    server.auto_update = true;
    let checked = Instant::now();
    engine.queue_busy.store(true, Ordering::Relaxed);
    engine.live()[0].state = State::Running;
    engine.live()[0].last_update_check = Some(checked);
    engine.live()[0].update_deferred = true;
    for _ in 0..20 {
        engine.live()[0].next_update_check = Some(checked);
        engine.check_for_update(0, &server);
        let live = engine.live();
        assert!(live[0].update_deferred);
        assert_eq!(live[0].last_update_check, Some(checked));
        assert!(live[0].next_update_check.is_some_and(|at| at > Instant::now()));
        assert!(!engine.update_checking.load(Ordering::Relaxed));
    }
    engine.live()[0].next_update_check = Some(checked);
    server.endpoint.push_str("-replaced");
    engine.check_for_update(0, &server);
    assert_eq!(
        engine.live()[0].next_update_check,
        Some(checked),
        "a replaced profile must not delay its successor"
    );
}

#[test]
fn startup_turn_follows_readiness_and_memory_without_a_timer() {
    let engine = two_servers(false);
    let gib = 1_u64 << 30;
    engine.start_available.store(4 * gib - 1, Ordering::Relaxed);
    engine.live()[0].state = State::Starting;
    lock(&engine.queue).push_back(Queued::Start(1));
    engine.pump_queue();
    assert_eq!(engine.waiting_for(1), Some("start"));
    assert!(!engine.queue_busy.load(Ordering::Relaxed));
    assert!(engine.start_wait_reason().unwrap().contains("one"));

    LogNews::default().take(&mut engine.live()[0], String::new(), Some(Event::Ready), false, None);
    engine.pump_queue();
    assert_eq!(engine.state_of(0), Some(State::Running));
    assert_eq!(engine.waiting_for(1), Some("start"), "still short of memory");
    assert!(engine.start_wait_reason().unwrap().contains("GiB"));
    assert!(lock(&engine.next_queue_run).is_none(), "waiting did not start a cooldown");

    engine.start_available.store(4 * gib, Ordering::Relaxed);
    AFTER_DEQUEUE.set(Some(|engine| {
        assert!(engine.live()[1].start_retry.is_some());
        engine.cancel_waiting(1);
    }));
    engine.pump_queue();
    assert!(AFTER_DEQUEUE.take().is_none(), "immediately admitted at the threshold");
    assert_eq!(engine.queued(), 0);
}

#[test]
fn startup_turn_preserves_tickets_and_releases_on_exit_or_opt_out() {
    for job in [
        Queued::Start(1),
        Queued::Restart(1),
        Queued::StartOnly(1),
        Queued::UpdateStart(1, 42),
    ] {
        let engine = two_servers(false);
        engine.live()[0].state = State::Starting;
        lock(&engine.queue).push_back(job);
        engine.pump_queue();
        assert_eq!(engine.queued(), 1);
        if matches!(job, Queued::UpdateStart(..)) {
            assert!(matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(1, 42))));
        }
        assert!(engine.live()[1].start_retry.is_none());
        if matches!(job, Queued::StartOnly(_)) {
            engine.config().one_start_at_a_time = false;
            engine.start_available.store(0, Ordering::Relaxed);
        } else {
            engine.live()[0].state = State::Stopped;
        }
        AFTER_DEQUEUE.set(Some(|engine| engine.cancel_all_starts()));
        engine.pump_queue();
        assert!(AFTER_DEQUEUE.take().is_none());
    }
}

#[test]
fn queued_manual_starts_are_deduplicated_and_cancellable() {
    let root = TestDir::new("queued-hand-start");
    let engine = two_servers(false);
    let server = {
        let mut config = engine.config();
        let server = &mut config.servers[1];
        server.folder = root.to_string_lossy().into_owned();
        server.endpoint = "two".into();
        server.clone()
    };
    std::fs::create_dir_all(server.program().parent().unwrap()).unwrap();
    std::fs::write(server.program(), "").unwrap();
    engine.live()[0].state = State::Starting;
    for _ in 0..2 {
        assert_eq!(engine.start_outcome(1, Some("two")), Ok(crate::engine::Outcome::Queued));
    }
    assert_eq!(engine.queued(), 1);
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(1))));
    engine.live()[0].state = State::Running;
    assert_eq!(engine.start_outcome(1, Some("two")), Ok(crate::engine::Outcome::Queued));
    assert_eq!(engine.queued(), 1, "another click after readiness keeps its original turn");
    engine.cancel_waiting(1);
    engine.pump_queue();
    assert_eq!(engine.queued(), 0);
    assert_eq!(engine.live()[1].run_generation, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn p5_wc_preflight_exit_leaves_the_one_shot_armed() {
    let engine = Engine::new(
        with_run(Some(crate::config::OneShotRun {
            flags: vec![TRAITS.into()],
            ..Default::default()
        })),
        false,
    );
    engine.end_unseen_one_shots(0, &armed_server());
    assert!(armed(&engine));
    assert!(engine.config().one_shot_runs.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn p5_wa_supervisor_reports_save_failure_without_counting_a_crash() {
    let server = Server {
        auto_start: true,
        ..Server::default()
    };
    let mut entry = crate::engine::Live {
        state: State::Running,
        started: Some(Instant::now()),
        exit_asked: true,
        ..Default::default()
    };
    let end = end_run(&mut entry, &server, false, AUTO_START_DELAY, true, None);
    assert_eq!(entry.state, State::Stopped);
    assert_eq!(end.failure, Some("The world was not saved before the game unit stopped"));
    assert!(end.not_saved && !end.outside && end.quick.is_none());
    assert!(!entry.log.iter().any(|line| line.contains("Server stopped")));
    assert_eq!(entry.quick_deaths, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn p5_wc_an_outside_stop_holds_keep_running() {
    let server = Server {
        auto_start: true,
        ..Server::default()
    };
    let mut entry = crate::engine::Live {
        state: State::Running,
        exit_asked: true,
        ..Default::default()
    };
    let end = end_run(&mut entry, &server, false, AUTO_START_DELAY, false, Some(AUTO_START_DELAY));
    assert!(end.outside && end.failure.is_none());
    assert!(entry.auto_start_paused_until.is_some_and(|until| until > Instant::now()));
}

thread_local! {
    pub(super) static AFTER_DEQUEUE: std::cell::Cell<Option<AfterDequeue>> = const { std::cell::Cell::new(None) };
    pub(super) static BEFORE_RESTART_RELEASE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static DURING_SAMPLE: std::cell::Cell<Option<fn(&Engine)>> = const { std::cell::Cell::new(None) };
    /// Runs in `dispatch` once the profiles that went are let go, before any is woken.
    pub(super) static AFTER_RETAIN: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[test]
fn keep_running_yields_to_a_dequeued_update_start() {
    let folder = TestDir::new("dequeued-update-start");
    let server = Server {
        endpoint: "queued".into(),
        folder: folder.to_string_lossy().into_owned(),
        auto_start: true,
        ..Server::default()
    };
    let program = server.program();
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::write(program, "").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].offline_since = Some(Instant::now() - AUTO_START_DELAY - Duration::from_secs(1));
    lock(&engine.queue).push_back(Queued::UpdateStart(0, 0));
    AFTER_DEQUEUE.set(Some(|engine| {
        assert!(lock(&engine.queue).is_empty());
        let server = engine.server(0).unwrap();
        engine.auto_start(0, &server);
        assert!(lock(&engine.last_auto_start).is_none(), "the dequeued update owns the start");
        assert!(engine.live()[0].start_retry.is_some());
        engine.cancel_all_starts();
    }));

    engine.pump_queue();
    assert!(AFTER_DEQUEUE.take().is_none());
}

#[test]
fn a_stale_restart_release_leaves_the_new_turn_alone() {
    for new_owner in [0, 1] {
        let engine = two_servers(true);
        let a = engine.server(0).unwrap();
        let b = engine.server(new_owner).unwrap();
        engine.live()[0].state = State::Running;
        // Releasable because the server has been back up past the cooldown. (An Instant RESTART_WAIT ago doesn't
        // exist on a machine up for less than that, as after a reboot.)
        let since = Instant::now();
        let up = Instant::now() - RESTART_COOLDOWN - Duration::from_secs(1);
        *lock(&engine.restart_hold) = Some((restart_owner(&a), since, Some(up)));

        let (releasing, snapshot) = mpsc::sync_channel(0);
        let (changed, resume) = mpsc::sync_channel(0);
        let worker = engine.clone();
        let release = thread::spawn(move || {
            BEFORE_RESTART_RELEASE.replace(Some(Box::new(move || {
                releasing.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            })));
            worker.release_restart_hold();
        });
        snapshot.recv_timeout(Duration::from_secs(5)).unwrap();
        engine.give_back_restart_turn(&a);
        assert!(engine.take_restart_turn(&b));
        if new_owner != 0 {
            lock(&engine.restart_hold).as_mut().unwrap().1 = since;
        }
        let replacement = lock(&engine.restart_hold).clone();
        changed.send(()).unwrap();
        release.join().unwrap();
        assert_eq!(*lock(&engine.restart_hold), replacement);
    }
}

#[test]
fn stalled_global_maintenance_leaves_reports_and_session_checks_free() {
    let engine = two_servers(true);
    for server in &mut engine.config().servers {
        server.endpoint.clone_from(&server.name);
    }
    let frozen = engine.server(0).unwrap();
    let (maintenance_entered, maintenance_started) = mpsc::channel();
    let (finish_maintenance, maintenance_wait) = mpsc::channel();
    let maintenance_wait = std::sync::Mutex::new(maintenance_wait);
    *lock(&engine.pretend_supervise_globals) = Some(Arc::new(move || {
        maintenance_entered.send(()).unwrap();
        let _ = lock(&maintenance_wait).recv();
    }));
    let (profile_entered, profile_started) = mpsc::channel();
    let (finish_profile, profile_wait) = mpsc::channel();
    let profile_wait = std::sync::Mutex::new(profile_wait);
    let endpoint = frozen.endpoint.clone();
    *lock(&engine.pretend_supervise_disk) = Some(Arc::new(move |server| {
        if server.endpoint == endpoint {
            profile_entered.send(()).unwrap();
            let _ = lock(&profile_wait).recv();
        }
    }));
    let mut supervisor = Supervisor::default();
    let tick = Instant::now();
    supervisor.dispatch(&engine, tick, None);
    maintenance_started.recv_timeout(Duration::from_secs(5)).unwrap();
    profile_started.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_for(supervisor.reporting.as_ref().unwrap());
    engine.live()[0].ended_with_session = true;

    supervisor.dispatch(&engine, tick + DEGRADED_AFTER, None);
    assert!(
        supervisor.reports.is_empty(),
        "the report was dispatched while maintenance was stalled"
    );
    wait_for(supervisor.reporting.as_ref().unwrap());
    assert!(supervisor.global.as_ref().unwrap().busy());
    assert!(lock(&engine.notices)
        .list()
        .iter()
        .any(|notice| notice.endpoint == frozen.endpoint && notice.text == DEGRADED));
    assert!(!engine.live()[0].ended_with_session);
    assert!(lock(&engine.notices)
        .list()
        .iter()
        .any(|notice| notice.endpoint == frozen.endpoint && notice.text.contains("it is still down")));

    finish_maintenance.send(()).unwrap();
    finish_profile.send(()).unwrap();
    wait_for(supervisor.global.as_ref().unwrap());
    wait_for_pass(&supervisor.profiles[&frozen.endpoint]);
}

#[test]
#[cfg(windows)]
fn process_sampling_releases_shared_guards_and_discards_a_stale_sample() {
    let engine = two_servers(false);
    engine.config().servers[0].memory_restart_gb = 1;
    let server = engine.server(0).unwrap();
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].process = Some(Process::open(std::process::id()).unwrap());
        live[0].memory = u64::MAX;
        live[0].memory_over = MEMORY_SAMPLES - 1;
        live[0].last_poll = Some(Instant::now());
    }
    DURING_SAMPLE.set(Some(|engine| {
        let _config = engine.config.try_lock().expect("config is available while sampling");
        let mut live = engine.live.try_lock().expect("live state is available while sampling");
        live[0].run_generation += 1;
    }));

    engine.watch_process(0, &server);
    assert!(DURING_SAMPLE.take().is_none());
    assert!(
        engine.live()[0].restart_wanted.is_none(),
        "a stale sample cannot restart a different run"
    );
    assert_eq!(engine.live()[0].memory, u64::MAX);

    engine.live()[0].last_sample = None;
    engine.watch_process(0, &server);
    assert!((1..u64::MAX).contains(&engine.live()[0].memory));
}

#[test]
fn a_frozen_profile_does_not_stall_the_other_profiles() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    let (entered, blocked) = mpsc::channel();
    let (release, frozen) = mpsc::channel();
    let frozen = std::sync::Mutex::new(frozen);
    let visits = Arc::new(AtomicUsize::new(0));
    let engine = Engine::new(
        crate::config::Config {
            servers: ["frozen", "restart", "crash", "stop"]
                .into_iter()
                .map(|endpoint| Server {
                    endpoint: endpoint.into(),
                    name: endpoint.into(),
                    restart_enabled: endpoint == "restart",
                    ..Server::default()
                })
                .collect(),
            restart_countdown: 5,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let seen = visits.clone();
    *lock(&engine.pretend_supervise_disk) = Some(Arc::new(move |server| {
        if server.endpoint == "frozen" && seen.fetch_add(1, Ordering::Relaxed) == 0 {
            entered.send(()).unwrap();
            let _ = lock(&frozen).recv();
        }
    }));

    let mut supervisor = Supervisor::default();
    let tick = Instant::now();
    let due = Local::now() - TimeDelta::minutes(1);
    let countdown = schedule::countdown_start(due, 5);
    {
        let mut live = engine.live();
        live[1].state = State::Running;
        live[1].next_restart = Some(due);
        live[2].state = State::Running;
        live[3].state = State::Starting;
    }
    supervisor.dispatch(&engine, tick, Some(countdown - TimeDelta::seconds(1)));
    blocked.recv_timeout(Duration::from_secs(10)).unwrap();
    finish_healthy_passes(&mut supervisor);
    assert_eq!(engine.live()[1].state, State::Running);
    assert_eq!(engine.live()[1].next_restart, Some(due));

    assert!(engine.stop_as(3, Some("stop"), 0, "", After::Nothing, |_| true));
    lock(&engine.pretend_supervise_ended).extend(["crash".into(), "stop".into()]);
    supervisor.dispatch(&engine, tick + Duration::from_secs(1), Some(countdown));
    finish_healthy_passes(&mut supervisor);
    {
        let live = engine.live();
        assert!(
            live[1].stop_after == Some(After::Scheduled),
            "countdown reached the restart boundary"
        );
        assert_eq!(live[1].restart_handled, Some(due));
        assert_eq!(live[2].state, State::Stopped, "process exit was detected");
        assert_eq!(live[3].state, State::Stopped, "requested stop completed");
    }
    lock(&engine.pretend_supervise_ended).clear();
    assert!(lock(&engine.notices)
        .list()
        .iter()
        .any(|n| n.endpoint == "crash" && n.text.starts_with("Crashed after ")));

    let notice = || {
        lock(&engine.notices)
            .list()
            .iter()
            .find(|n| n.endpoint == "frozen" && n.text == DEGRADED)
            .map(|n| n.id)
    };
    assert_eq!(notice(), None);
    supervisor.dispatch(&engine, tick + DEGRADED_AFTER, Some(countdown));
    finish_healthy_passes(&mut supervisor);
    let id = notice().expect("one degradation notice");
    supervisor.dispatch(&engine, tick + DEGRADED_AFTER * 2, Some(countdown));
    finish_healthy_passes(&mut supervisor);
    assert_eq!(notice(), Some(id));
    assert_eq!(visits.load(Ordering::Relaxed), 1);

    release.send(()).unwrap();
    // Drain the completed worker so dispatch can observe its recovery and clear the notice.
    wait_for_pass(&supervisor.profiles["frozen"]);
    supervisor.dispatch(&engine, tick + DEGRADED_AFTER * 2, Some(countdown));
    finish_healthy_passes(&mut supervisor);
    assert_eq!(notice(), None);
}

/// With the NVIDIA OpenGL driver loaded every new thread leaves memory behind, so the once-a-second
/// watch must wake the threads it has, not make new ones each tick.
#[test]
fn reg_the_supervisor_reuses_its_threads_from_tick_to_tick() {
    use std::sync::atomic::AtomicUsize;
    const PROFILES: usize = 3;
    const PASSES: usize = 8;
    let visits: Arc<[AtomicUsize; PROFILES]> = Arc::default();
    let engine = Engine::new(
        crate::config::Config {
            servers: (0..PROFILES)
                .map(|n| Server {
                    endpoint: n.to_string(),
                    name: n.to_string(),
                    ..Server::default()
                })
                .collect(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let seen = visits.clone();
    *lock(&engine.pretend_supervise_disk) = Some(Arc::new(move |server| {
        seen[server.endpoint.parse::<usize>().unwrap()].fetch_add(1, Ordering::Relaxed);
    }));
    let supervisor = std::cell::RefCell::new(Supervisor::default());
    // Every pass finds the player poll due, and each poll that ran leaves `last_answer` set.
    let tick = |forget_answers: bool| {
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
            entry.last_poll = None;
            if forget_answers {
                entry.last_answer = None;
            }
        }
        supervisor.borrow_mut().dispatch(&engine, Instant::now(), None);
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(within(Duration::from_secs(30), || {
        tick(false);
        visits.iter().all(|seen| seen.load(Ordering::Relaxed) >= PASSES)
    }));
    // The threads still do their work after many wakes: another pass each, and another poll each.
    let before: Vec<usize> = visits.iter().map(|seen| seen.load(Ordering::Relaxed)).collect();
    tick(true);
    assert!(within(Duration::from_secs(30), || {
        tick(false);
        let passed = visits
            .iter()
            .zip(&before)
            .all(|(seen, before)| seen.load(Ordering::Relaxed) > *before);
        passed && engine.live().iter().all(|entry| entry.last_answer.is_some())
    }));
    // One for each profile and one for each profile's player poll, then reports, globals and the queue.
    assert_eq!(engine.supervise_threads.load(Ordering::Relaxed), 2 * PROFILES + 3);
    // Between passes none of them holds the engine, so it can still be dropped.
    assert!(within(Duration::from_secs(5), || Arc::strong_count(&engine) == 1));
    // A profile taken out of the list lets its thread go once its pass is over, and none is made for that.
    engine.config().servers.pop();
    assert!(within(Duration::from_secs(5), || {
        tick(false);
        supervisor.borrow().profiles.len() == PROFILES - 1
    }));
    // Its thread is gone, and so is the one that thread kept for its player polls.
    assert!(within(Duration::from_secs(5), || {
        engine.supervise_ended.load(Ordering::Relaxed) == 2
    }));
    assert_eq!(engine.supervise_threads.load(Ordering::Relaxed), 2 * PROFILES + 3);
}

/// A delayed pass can end after `dispatch` saw it running and before the profile is woken again.
/// The delay is then over, and a next pass that hangs too is a new one to tell.
#[test]
fn reg_a_delayed_pass_that_ends_as_the_next_is_woken_is_told_over() {
    let (entered, blocked) = mpsc::channel();
    let (release, frozen) = mpsc::channel::<()>();
    let frozen = std::sync::Mutex::new(frozen);
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![Server {
                endpoint: "frozen".into(),
                name: "frozen".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    *lock(&engine.pretend_supervise_disk) = Some(Arc::new(move |_| {
        entered.send(()).unwrap();
        let _ = lock(&frozen).recv();
    }));
    let notice = || {
        lock(&engine.notices)
            .list()
            .iter()
            .find(|n| n.endpoint == "frozen" && n.text == DEGRADED)
            .map(|n| n.id)
    };
    let mut supervisor = Supervisor::default();
    let tick = Instant::now();
    supervisor.dispatch(&engine, tick, None);
    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_for(supervisor.reporting.as_ref().unwrap());
    supervisor.dispatch(&engine, tick + DEGRADED_AFTER, None);
    wait_for(supervisor.reporting.as_ref().unwrap());
    let first = notice().expect("the first delay is told");

    let (finish, busy) = (release.clone(), supervisor.profiles["frozen"].worker.busy.clone());
    AFTER_RETAIN.set(Some(Box::new(move || {
        finish.send(()).unwrap();
        assert!(within(Duration::from_secs(5), || !busy.load(Ordering::Acquire)));
    })));
    let woken = tick + DEGRADED_AFTER + Duration::from_secs(1);
    supervisor.dispatch(&engine, woken, None);
    // The pass it was woken for hangs as well.
    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_for(supervisor.reporting.as_ref().unwrap());
    assert_eq!(notice(), None, "the first delay is told over");

    supervisor.dispatch(&engine, woken + DEGRADED_AFTER, None);
    wait_for(supervisor.reporting.as_ref().unwrap());
    let second = notice().expect("the second delay is told");
    assert_ne!(second, first);
    drop(release);
}

fn finish_healthy_passes(supervisor: &mut Supervisor) {
    for endpoint in ["restart", "crash", "stop"] {
        wait_for_pass(&supervisor.profiles[endpoint]);
    }
    wait_for(supervisor.reporting.as_ref().unwrap());
    wait_for(supervisor.global.as_ref().unwrap());
    wait_for(supervisor.queue.as_ref().unwrap());
}

fn wait_for_pass(pass: &ProfilePass) {
    wait_for(&pass.worker);
}

/// Until the pass the worker was woken for is over.
fn wait_for<J: Send + 'static>(worker: &Worker<J>) {
    assert!(within(Duration::from_secs(5), || !worker.busy()));
    assert!(!worker.panicked.load(Ordering::Acquire), "a pass panicked");
}

#[test]
fn a_pass_that_panics_is_seen_and_leaves_its_thread_for_the_next() {
    let worker = Worker::start("test", |fail: bool| assert!(!fail, "this test's own panic")).unwrap();
    worker.wake(true);
    assert!(within(Duration::from_secs(5), || !worker.busy()));
    assert!(worker.panicked.load(Ordering::Acquire));
    worker.wake(false);
    assert!(within(Duration::from_secs(5), || !worker.busy()));
}

#[test]
fn supervised_console_calls_ignore_a_reordered_or_removed_profile() {
    let engine = Engine::new(
        crate::config::Config {
            servers: ["first", "other"]
                .into_iter()
                .map(|endpoint| Server {
                    endpoint: endpoint.into(),
                    dynamic_enabled: true,
                    rcon_enabled: true,
                    ..Server::default()
                })
                .collect(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[1].state = State::Running;
    {
        let mut config = engine.config();
        let mut live = engine.live();
        config.servers.swap(0, 1);
        live.swap(0, 1);
    }
    let assert_ignored = || {
        assert!(!engine.refresh_dynamic_as(0, "first"));
        engine.send_command_as(0, Some("first"), "Broadcast stale".into());
        assert!(!engine.live()[0].dynamic_refreshing);
        assert!(lock(&engine.toasts).is_empty());
    };
    assert_ignored();
    {
        let mut config = engine.config();
        let mut live = engine.live();
        config.servers.remove(1);
        live.remove(1);
    }
    assert_ignored();
}

thread_local! {
    /// A stand-in for a slow drive: each log read on this thread waits this long first.
    pub(super) static SLOW_READ: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

#[test]
fn manual_app_checks_work_with_automatic_checks_off_and_coalesce() {
    use super::{lock, AppCheckStatus, Engine};
    use crate::config::{Config, UPDATE_PROJECT};
    let engine = Engine::new(
        Config {
            update_project: String::new(),
            update_test_releases: true,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    assert!(engine.begin_app_check(false).is_none());
    let once = engine.begin_app_check(true).unwrap();
    assert_eq!(once.project, UPDATE_PROJECT);
    assert!(once.test);
    assert!(engine.begin_app_check(true).is_none());
    assert_eq!(lock(&engine.toasts).len(), 1);
    engine.publish_app_check(once, Ok(None), true);
    assert!(matches!(lock(&engine.app_checks).status, AppCheckStatus::Checked(_, None)));
    assert!(engine.config().update_project.is_empty());
    assert!(engine.begin_app_check(false).is_none());

    {
        let mut config = engine.config();
        config.update_project = "example/hub".into();
        engine.invalidate_app_check(Some(std::time::Duration::from_secs(60)));
    }
    assert!(engine.begin_app_check(false).is_none(), "wait for the edit to finish");
    engine.finish_app_source_edit();
    let automatic = engine.begin_app_check(false).unwrap();
    assert_eq!(automatic.project, "example/hub");
    assert!(engine.begin_app_check(true).is_none(), "join the running check");
    engine.publish_app_check(automatic, Err("offline".into()), false);
    assert!(matches!(&lock(&engine.app_checks).status, AppCheckStatus::Failed(_, reason) if reason == "offline"));
    assert!(lock(&engine.toasts).back().unwrap().text.contains("offline"));
    assert!(engine.begin_app_check(false).is_none(), "no tight loop after an error");
    assert!(engine.begin_app_check(true).is_some(), "a retry is allowed");
}

#[test]
fn automatic_app_checks_retry_once_without_moving_the_hourly_deadline() {
    use super::{lock, Engine, APP_CHECK_RETRY};
    use std::time::Instant;
    let engine = Engine::new(
        crate::config::Config {
            update_project: crate::config::UPDATE_PROJECT.into(),
            update_test_releases: true,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let offline = || {
        Err(crate::appupdate::CheckError {
            message: "offline".into(),
            transient: true,
        })
    };
    let first = engine.begin_app_check(false).unwrap();
    assert!(first.test && !first.retry);
    let hourly = lock(&engine.app_checks).next.unwrap();
    assert!(engine.begin_app_check(true).is_none(), "manual joins the automatic request");
    let earliest = Instant::now() + APP_CHECK_RETRY;
    engine.publish_app_check(first, offline(), false);
    assert!(engine.begin_app_check(false).is_none());
    {
        let mut clock = lock(&engine.app_checks);
        let retry = clock.retry_at.unwrap();
        assert!(retry >= earliest && retry <= Instant::now() + APP_CHECK_RETRY && retry < hourly);
        clock.retry_at = Some(Instant::now());
    }
    let retry = engine.begin_app_check(false).unwrap();
    assert!(retry.retry && retry.test);
    assert!(engine.begin_app_check(true).is_none());
    engine.publish_app_check(retry, offline(), false);
    assert!(engine.begin_app_check(false).is_none());
    {
        let mut clock = lock(&engine.app_checks);
        assert_eq!(clock.next, Some(hourly));
        assert!(clock.retry_at.is_none());
        clock.next = Some(Instant::now());
    }
    let regular = engine.begin_app_check(false).unwrap();
    assert!(!regular.retry);
    assert!(engine.begin_app_check(true).is_none());
    engine.publish_app_check(regular, Err("rate limited".into()), false);
    assert!(lock(&engine.app_checks).retry_at.is_none());
}

#[test]
fn disabling_app_checks_cancels_pending_retries_and_keeps_manual_requests_one_time() {
    use super::{lock, Engine};
    let engine = Engine::new(
        crate::config::Config {
            update_project: crate::config::UPDATE_PROJECT.into(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let offline = || {
        Err(crate::appupdate::CheckError {
            message: "offline".into(),
            transient: true,
        })
    };
    let automatic = engine.begin_app_check(false).unwrap();
    assert!(engine.begin_app_check(true).is_none());
    engine.publish_app_check(automatic, offline(), false);
    assert!(lock(&engine.app_checks).retry_at.is_some());
    {
        let mut config = engine.config();
        config.update_project.clear();
        engine.invalidate_app_check(None);
    }
    assert!(lock(&engine.app_checks).retry_at.is_none());
    assert!(engine.begin_app_check(false).is_none());
    let once = engine.begin_app_check(true).unwrap();
    engine.publish_app_check(once, offline(), true);
    assert!(lock(&engine.app_checks).retry_at.is_none());
    assert!(engine.begin_app_check(false).is_none());
}

#[test]
fn a_superseded_source_cannot_publish_an_offer_or_notes() {
    use super::{lock, Engine};
    use crate::appupdate::{Notes, Release};
    let engine = Engine::new(
        crate::config::Config {
            update_project: "owner/old".into(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let old = engine.begin_app_check(false).unwrap();
    let offer = |name: &str| {
        Some(Release {
            version: "2.0.0".into(),
            page: format!("https://github.com/owner/{name}/releases"),
            notes: Some(Notes {
                name: String::new(),
                body: name.into(),
            }),
            package: None,
        })
    };
    {
        let mut settings = engine.config();
        settings.update_project = "owner/current".into();
        engine.invalidate_app_check(None);
    }
    let current = engine.begin_app_check(false).unwrap();
    engine.publish_app_check(current, Ok(offer("current")), false);
    engine.publish_app_check(old, Ok(offer("old")), true);
    assert_eq!(lock(&engine.app_update).as_ref().unwrap().notes.as_ref().unwrap().body, "current");
    assert!(lock(&engine.toasts).is_empty(), "obsolete manual notices are discarded too");
    let retry = engine.begin_app_check(true).unwrap();
    engine.publish_app_check(retry, Err("offline".into()), true);
    assert_eq!(lock(&engine.app_update).as_ref().unwrap().notes.as_ref().unwrap().body, "current");
    // A disable/re-enable of the very same repo still invalidates its older ticket.
    let before_disable = engine.begin_app_check(true).unwrap();
    {
        let mut settings = engine.config();
        settings.update_project.clear();
        engine.invalidate_app_check(None);
        settings.update_project = "owner/current".into();
        engine.invalidate_app_check(None);
    }
    engine.publish_app_check(before_disable, Ok(offer("old")), false);
    assert!(lock(&engine.app_update).is_none());
    assert!(matches!(lock(&engine.app_checks).status, super::AppCheckStatus::Idle));
}

#[test]
fn the_supervisor_cleans_up_an_expired_profile_after_rates_are_served_with_rcon_off() {
    use crate::config::{Config, DynamicProfile, Server};
    use crate::engine::{Engine, State};
    use chrono::TimeZone;
    let root = TestDir::new("hub-rate-cleanup");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        dynamic_enabled: true,
        rcon_enabled: false,
        dynamic_profiles: vec![DynamicProfile {
            id: "boost".into(),
            kind: super::dynamic::KIND_ONE_OFF,
            start_date: "2026-11-07".into(),
            end_date: "2026-11-07".into(),
            from: "09:00".into(),
            to: "10:00".into(),
            delete_when_done: true,
            ..DynamicProfile::default()
        }],
        ..Server::default()
    };
    std::fs::create_dir_all(server.ini_dir()).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[0].applied_line = "Map?listen -UseDynamicConfig".into();
    let now = chrono::Local.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap();
    engine.push_live_settings(0, &server, now);
    assert_eq!(
        engine.config().servers[0].dynamic_profiles.len(),
        1,
        "wait for a complete rate response"
    );
    {
        let mut live = engine.live();
        let d = &mut live[0].dynamic_delivery;
        let body = d.published().unwrap().to_string();
        assert!(d.fetched(d.generation(), &body));
        assert!(live[0].dynamic_retry.is_none());
    }
    engine.push_live_settings(0, &server, now);
    assert!(engine.config().servers[0].dynamic_profiles.is_empty());
}

#[test]
fn wild_dinos_are_never_cleared_without_their_backup() {
    use crate::engine::{Engine, State};
    let server = crate::config::Server {
        endpoint: "a".into(),
        dino_wipe: true,
        ..crate::config::Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    // A settings upload is being written while it runs.
    engine.live()[0].writing_settings = true;
    let refused = engine.clear_wild_dinos_as(0, "a").expect_err("a remote wipe is refused");
    assert!(refused.contains("backup"), "{refused}");
    assert!(engine.reserve_dino_wipe(0, "a").is_err());
    assert!(!engine.live()[0].backing_up, "nothing was reserved");
    // The timed wipe is due, so it waits for the next pass rather than going ahead.
    let due = std::time::Instant::now() - std::time::Duration::from_secs(1);
    engine.live()[0].next_dino_wipe = Some(due);
    engine.wipe_dinos(0, &server);
    let next = engine.live()[0].next_dino_wipe.expect("still planned");
    assert!(next <= std::time::Instant::now(), "tried again on the next pass");
    engine.live()[0].writing_settings = false;
    // Another backup already under way counts the same.
    engine.live()[0].backing_up = true;
    assert!(engine.clear_wild_dinos_as(0, "a").is_err());
    engine.live()[0].backing_up = false;
    engine.live()[0].state = State::Stopped;
    assert_eq!(engine.clear_wild_dinos_as(0, "a"), Err(super::NOT_RUNNING.to_string()));
}

#[cfg(windows)]
#[test]
fn an_archive_failure_after_reservation_sends_no_wipe_or_chat() {
    use crate::engine::{Engine, State};
    let root = std::env::temp_dir().join(format!("hub-dino-backup-{}-{:?}", std::process::id(), std::thread::current().id()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let forbidden = root.join("not-a-directory");
    let server = Server {
        endpoint: "test".into(),
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        backup_dir: forbidden.to_string_lossy().into_owned(),
        rcon_port: listener.local_addr().unwrap().port(),
        rcon_enabled: true,
        ..Server::default()
    };
    std::fs::create_dir_all(server.saves_dir()).unwrap();
    std::fs::write(&forbidden, b"not a directory").unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    std::fs::write(&world, b"world").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.state = State::Running;
        entry.process = crate::process::Process::open_or_watch(std::process::id());
        entry.run_world = Some(world);
        entry.applied_line = launch::arguments(&server);
        entry.recovery_run = crate::engine::RunFiles::capture(&server, &entry.applied_line);
        entry.run_binds = Some(launch::effective(&server));
        entry.run_password = Some(server.rcon_password.clone());
    }
    let (server, run) = engine.reserve_dino_wipe(0, "test").unwrap();
    engine.wipe_wild_dinos_now(0, &server, &run);
    assert!(engine.live()[0]
        .log
        .iter()
        .any(|line| line.contains("backup failed; the wild dinos were not cleared")));
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_timed_settings_backup_waits_out_an_upload_or_a_backup() {
    use crate::engine::{Engine, State};
    let server = crate::config::Server {
        endpoint: "a".into(),
        settings_backup: true,
        ..crate::config::Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    let due = std::time::Instant::now() - std::time::Duration::from_secs(1);
    for (writing, backing) in [(true, false), (false, true)] {
        engine.live()[0].next_settings_backup = Some(due);
        engine.live()[0].writing_settings = writing;
        engine.live()[0].backing_up = backing;
        engine.back_up_settings(0, &server);
        assert_eq!(
            engine.live()[0].next_settings_backup,
            Some(due),
            "still due, so it's tried on the next pass"
        );
    }
}

#[test]
fn an_upload_waits_out_a_timed_settings_backup_reading_the_files() {
    use crate::engine::{Engine, State};
    let root = TestDir::new("hub-settings-zip");
    let server = crate::config::Server {
        endpoint: "a".into(),
        settings_backup: true,
        folder: root.to_string_lossy().into_owned(),
        ..crate::config::Server::default()
    };
    std::fs::create_dir_all(server.ini_dir()).unwrap();
    std::fs::write(server.ini_dir().join("Game.ini"), "[x]\n").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    // While the zip reads the files, an upload, a hold, a removal or a second zip all wait.
    engine.live()[0].settings_zip = true;
    assert!(engine.hold_for_settings(0, "a").is_err(), "no upload");
    engine.live()[0].state = State::Stopped;
    assert!(!engine.hold_all(&[0]), "no move or restore");
    assert!(engine.remove_server(0).is_err(), "no removal");
    let due = std::time::Instant::now() - std::time::Duration::from_secs(1);
    engine.live()[0].next_settings_backup = Some(due);
    engine.back_up_settings(0, &server);
    assert_eq!(engine.live()[0].next_settings_backup, Some(due), "no second zip");
    engine.live()[0].settings_zip = false;
    // The mark goes even when the zip panics.
    engine.live()[0].settings_zip = true;
    let mark = super::SettingsZip {
        engine: engine.clone(),
        index: 0,
        server: server.clone(),
    };
    assert!(std::thread::spawn(move || {
        let _mark = mark;
        panic!("the zip went wrong");
    })
    .join()
    .is_err());
    assert!(!engine.live()[0].settings_zip);
    // A real one marks the server and lets go when it's done.
    engine.back_up_settings(0, &server);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while engine.live()[0].settings_zip {
        assert!(std::time::Instant::now() < deadline, "the zip never let go");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        engine.live()[0]
            .next_settings_backup
            .is_some_and(|next| next > std::time::Instant::now()),
        "it ran"
    );
    assert!(engine.hold_for_settings(0, "a").is_ok(), "free again");
}

#[test]
fn a_settings_backup_by_hand_reserves_the_files_too() {
    use crate::engine::{Engine, State};
    let server = crate::config::Server {
        endpoint: "a".into(),
        ..crate::config::Server::default()
    };
    let line = crate::launch::arguments(&server);
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[0].applied_line = line;
    assert_eq!(
        engine.reserve_settings_zip(0, "b").err().as_deref(),
        Some(crate::engine::LIST_MOVED),
        "only the server picked"
    );
    // Refused during an upload, a backup or another settings zip.
    for set in [
        |l: &mut crate::engine::Live| l.writing_settings = true,
        |l: &mut crate::engine::Live| l.backing_up = true,
        |l: &mut crate::engine::Live| l.settings_zip = true,
    ] {
        set(&mut engine.live()[0]);
        assert!(engine.reserve_settings_zip(0, "a").is_err());
        let live = &mut engine.live()[0];
        (live.writing_settings, live.backing_up, live.settings_zip) = (false, false, false);
    }
    let mark = engine.reserve_settings_zip(0, "a").expect("free");
    assert!(engine.live()[0].settings_zip);
    assert!(engine.hold_for_settings(0, "a").is_err(), "an upload waits for the zip");
    drop(mark);
    assert!(!engine.live()[0].settings_zip, "let go when done");
    let (held, _) = engine.hold_for_settings(0, "a").expect("free again");
    assert!(engine.reserve_settings_zip(0, "a").is_err(), "and the zip waits for an upload");
    engine.release_settings(&held);
}

#[test]
fn a_shared_folder_server_is_found_by_its_game_port() {
    let line = "\"C:\\a\\ArkAscendedServer.exe\" start TheIsland_WP?Port=77770?RCONEnabled=True?port=7777 -log";
    assert!(super::started_on_port(line, 7777));
    assert!(
        super::started_on_port("x TheIsland_WP?Port=7777 -port=7790", 7790),
        "the flag form, later, wins"
    );
    assert!(super::started_on_port("x TheIsland_WP?Port=7777", 7777));
    assert!(!super::started_on_port("x TheIsland_WP?Port=77770?RCONEnabled=True", 7777));
    assert!(!super::started_on_port("x TheIsland_WP?QueryPort=7777", 7778));
}

#[test]
fn a_rolled_back_install_is_never_up_to_date() {
    use super::update_available;
    assert!(!update_available(Some("5"), Some("5"), ""));
    assert!(
        update_available(Some("5"), Some("5"), "123"),
        "the build id is the latest one's, the files are not"
    );
    assert!(update_available(Some("4"), Some("5"), ""));
    assert!(!update_available(Some("5"), None, "123"), "no answer from Steam says nothing");
    // Update all asks the same through `up_to_date`.
    let root = TestDir::new("hub-rolled-back-latest");
    std::fs::create_dir_all(root.join("steamapps")).unwrap();
    std::fs::write(
        root.join("steamapps").join("appmanifest_2430930.acf"),
        "\"AppState\"\n{\n\t\"buildid\"\t\t\"5\"\n}\n",
    )
    .unwrap();
    let server = crate::config::Server {
        folder: root.to_string_lossy().into_owned(),
        rollback_manifest: "123".into(),
        ..crate::config::Server::default()
    };
    let engine = crate::engine::Engine::new(
        crate::config::Config {
            servers: vec![server],
            ..crate::config::Config::default()
        },
        false,
    );
    *crate::engine::lock(&engine.steam_app_info) = Some((
        std::time::Instant::now(),
        r#""2430930" { "depots" { "branches" { "public" { "buildid" "5" } }
        "2430931" { "manifests" { "public" { "gid" "55" } } } } }"#
            .into(),
    ));
    assert_eq!(engine.up_to_date(0), Some(false));
    engine.config().servers[0].rollback_manifest.clear();
    assert_eq!(engine.up_to_date(0), Some(true));
}

#[test]
fn an_unconfirmed_roster_is_taken_only_when_the_same_text_repeats() {
    let mut pending = None;
    assert!(
        super::accept_roster(&mut pending, "a", true, false, false),
        "a confirmed answer always counts"
    );
    assert!(!super::accept_roster(&mut pending, "cut one", false, false, false));
    assert!(
        !super::accept_roster(&mut pending, "cut two", false, false, false),
        "a varying answer never builds up"
    );
    assert!(!super::accept_roster(&mut pending, "same", false, false, false));
    assert!(!super::accept_roster(&mut pending, "same", false, false, false));
    assert!(
        super::accept_roster(&mut pending, "same", false, false, false),
        "the third identical one is a real roster"
    );
    assert!(
        !super::accept_roster(&mut pending, "same", false, false, false),
        "and the count starts over"
    );
    assert!(super::accept_roster(&mut pending, "b", true, false, false) && pending.is_none());
}

#[test]
fn repeated_cut_off_replies_never_shrink_a_fresh_roster() {
    let mut pending = None;
    for _ in 0..5 {
        assert!(
            !super::accept_roster(&mut pending, "cut", false, true, false),
            "fewer players than the fresh roster holds"
        );
    }
    // An older roster has nothing left to protect, so three identical polls in a row take it.
    assert!(!super::accept_roster(&mut pending, "cut", false, true, true));
    assert!(!super::accept_roster(&mut pending, "cut", false, true, true));
    assert!(super::accept_roster(&mut pending, "cut", false, true, true));
    // A failed poll in between (the caller clears the count) starts the repeats again.
    assert!(!super::accept_roster(&mut pending, "cut", false, false, false));
    assert!(!super::accept_roster(&mut pending, "cut", false, false, false));
    pending = None;
    assert!(
        !super::accept_roster(&mut pending, "cut", false, false, false),
        "the count restarted"
    );
}

#[test]
fn a_wrong_map_is_told_once_when_two_checks_in_a_row_agree() {
    let mut entry = crate::engine::Live::default();
    let mut seen = |map: &str, launched: &str| note_map(&mut entry, map, launched);
    assert_eq!(seen("TheIsland_WP", "Ragnarok_WP"), None, "once isn't sure");
    assert_eq!(seen("Ragnarok_WP", "Ragnarok_WP"), None);
    assert_eq!(seen("TheIsland_WP", "Ragnarok_WP"), None, "not in a row");
    assert_eq!(
        seen("TheIsland_WP", "Ragnarok_WP").as_deref(),
        Some("Loaded The Island instead of Ragnarok.")
    );
    assert_eq!(seen("TheIsland_WP", "Ragnarok_WP"), None, "told already");
    for _ in 0..3 {
        assert_eq!(seen("theisland_wp", "TheIsland_WP"), None);
    }
}

/// Writes `world` in `saves` as if it was saved `ago` before now.
fn saved_world(saves: &Path, world: &str, ago: Duration) {
    let file = saves.join(world);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"world").unwrap();
    let at = std::time::SystemTime::now() - ago;
    File::options().write(true).open(&file).unwrap().set_modified(at).unwrap();
}

#[test]
fn a_wrong_map_is_known_from_its_world_only_when_nothing_else_explains_it() {
    let secs = Duration::from_secs;
    const ISLAND: &str = "TheIsland_WP/TheIsland_WP.ark";
    let look = |launched: &str, worlds: &[(&str, u64)]| {
        let root = TestDir::new("wrong-map");
        for (world, ago) in worlds {
            saved_world(&root, world, secs(*ago));
        }
        let began = std::time::SystemTime::now() - secs(300);
        other_world_saved(&root.join(launched).join(format!("{launched}.ark")), began)
    };
    let gone = "NoSuchMap_WP";
    assert_eq!(look(gone, &[(ISLAND, 60)]), Some("TheIsland_WP"));
    // The game's dated copy of the world it loaded, and a map not played now, change nothing.
    let copy = "TheIsland_WP/TheIsland_WP_24.12.2026_10.22.57.ark";
    let more = [(ISLAND, 60), (copy, 60), ("Ragnarok_WP/Ragnarok_WP.ark", 9000)];
    assert_eq!(look(gone, &more), Some("TheIsland_WP"));
    let club = "BobsMissions/BobsMissions_WP.ark";
    assert_eq!(look(gone, &[(club, 60)]), Some("BobsMissions_WP"));

    type Worlds<'a> = &'a [(&'a str, u64)];
    let silent: [(&str, Worlds, &str); 10] = [
        ("Ragnarok_WP", &[(ISLAND, 400)], "a map on its very first start, after another one"),
        (gone, &[(ISLAND, 295)], "a clock put back a little between the two runs"),
        (gone, &[], "nothing is saved yet"),
        (gone, &[(ISLAND, 60), ("NoSuchMap_WP/NoSuchMap_WP.ark", 9000)], "it has a world"),
        (
            gone,
            &[(ISLAND, 60), ("NoSuchMap/NoSuchMap_WP.ark", 60)],
            "its world is in another folder",
        ),
        (
            gone,
            &[(ISLAND, 60), ("Other/OtherName.ark", 60)],
            "a mod map that saves under another name",
        ),
        (gone, &[(ISLAND, 60), ("Ragnarok_WP/Ragnarok_WP.ark", 60)], "two worlds were saved"),
        (gone, &[("Copies/TheIsland_WP.ark", 60)], "a world outside its own folder"),
        (
            "TheIslandReborn_WP",
            &[(ISLAND, 60)],
            "a remake that saves as the map it is made from",
        ),
        (
            "ScorchedEarthRM_WP",
            &[("ScorchedEarth_WP/ScorchedEarth_WP.ark", 60)],
            "an older name of the same map",
        ),
    ];
    let wrong: Vec<_> = silent
        .into_iter()
        .filter(|(launched, worlds, _)| look(launched, worlds).is_some())
        .map(|(.., why)| why)
        .collect();
    assert!(wrong.is_empty(), "told in spite of: {wrong:#?}");
    // A clock that was ahead: the file is from later than now.
    let root = TestDir::new("wrong-map-clock");
    saved_world(&root, ISLAND, Duration::ZERO);
    let later = std::time::SystemTime::now() + secs(600);
    let file = File::options().write(true).open(root.join(ISLAND)).unwrap();
    file.set_modified(later).unwrap();
    assert_eq!(
        other_world_saved(&root.join(gone).join("NoSuchMap_WP.ark"), std::time::SystemTime::now() - secs(300)),
        None
    );
}

#[test]
fn only_a_server_with_the_save_folder_to_itself_is_judged_by_it() {
    let root = TestDir::new("shared-worlds");
    let server = |folder: &str, args: &str| Server {
        folder: root.join(folder).to_string_lossy().into_owned(),
        map: "NoSuchMap_WP".into(),
        extra_args: args.into(),
        ..Server::default()
    };
    let own = server("one", "");
    let world = own.saves_dir().join("NoSuchMap_WP.ark");
    for (other, shared) in [
        (server("one", ""), true),
        (server("two", ""), false),
        (server("one", "?AltSaveDirectoryName=Second"), false),
        // Its save folder can't be followed, so it may be this one.
        (server("one", "?AltSaveDirectoryName=..\\Shared"), true),
        (server("two", "?AltSaveDirectoryName=..\\Shared"), false),
    ] {
        assert_eq!(
            shares_worlds(&own, &world, &other, None),
            shared,
            "{} {}",
            other.folder,
            other.extra_args
        );
    }
    // Its settings name another folder by now, but the game it runs still saves here.
    let (moved, runs) = (
        server("one", "?AltSaveDirectoryName=Second"),
        server("one", "").saves_dir().join("TheIsland_WP.ark"),
    );
    assert!(shares_worlds(&own, &world, &moved, Some(&runs)));
}

#[test]
fn a_wrong_map_seen_in_the_save_folder_is_told_at_once_and_epic_adds_nothing() {
    let (root, server, engine, posted) = read_server("map-folder", State::Running, |s| s.map = "NoSuchMap_WP".into());
    let text = "Loaded The Island instead of NoSuchMap_WP.";
    let ready = |engine: &Engine| {
        let mut live = engine.live();
        let line = live[0].applied_line.clone();
        live[0].run_binds = Some(launch::effective_line(&line, &server));
        live[0].run_world = launch::world_on_line(&server, &line);
        live[0].started = Instant::now().checked_sub(Duration::from_secs(120));
    };
    ready(&engine);
    saved_world(
        server.saves_dir().parent().unwrap(),
        "TheIsland_WP/TheIsland_WP.ark",
        Duration::from_secs(20),
    );
    engine.check_world_folder(0, &server);
    assert_eq!(engine.live()[0].world_looked, None, "not before the game says it is up");
    engine.live()[0].event_counts[Event::Ready.slot()] = 1;
    engine.live()[0].run_binds.as_mut().unwrap().guessed = true;
    engine.check_world_folder(0, &server);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(engine.live()[0].wrong_map, None, "a guessed launch line is never judged");
    {
        let mut live = engine.live();
        live[0].run_binds.as_mut().unwrap().guessed = false;
        live[0].world_looked = None;
    }
    let told = || lock(&engine.notices).list().iter().filter(|n| n.text == text).count();
    assert_eq!(told(), 0);
    engine.check_world_folder(0, &server);
    assert!(within(Duration::from_secs(10), || told() == 1 && has(&posted, text)));
    assert_eq!(engine.live()[0].wrong_map, Some(("TheIsland_WP".into(), true)));
    // Epic finds the same later, twice.
    for _ in 0..2 {
        assert_eq!(note_map(&mut engine.live()[0], "TheIsland_WP", "NoSuchMap_WP"), None);
    }
    // One look a run, also when the file is written again.
    engine.live()[0].wrong_map = None;
    engine.check_world_folder(0, &server);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(engine.live()[0].wrong_map, None);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn maps_are_compared_by_name_and_shown_as_they_were_written() {
    let told = |seen: &str, launched: &str| {
        let mut entry = crate::engine::Live::default();
        note_map(&mut entry, seen, launched).or_else(|| note_map(&mut entry, seen, launched))
    };
    for (seen, launched, text) in [
        ("TheIsland_WP", "HG_desert", "Loaded The Island instead of HG_desert."),
        ("TheIsland_WP", "My_Map2_WP", "Loaded The Island instead of My_Map2_WP."),
        ("TheIsland", "TheIslandReborn_WP", "Loaded TheIsland instead of TheIslandReborn_WP."),
    ] {
        assert_eq!(told(seen, launched).as_deref(), Some(text));
    }
    let long = "x".repeat(101);
    for (seen, launched) in [
        ("Svartalfheim_WP", "Svartalfheim_Reimagined_WP"),
        ("Reef_2x3_WP", "TheIsland_WP"),
        ("TheIsland_WP", ""),
        ("The Island", "TheIsland_WP"),
        ("hg_desert", "HG_desert"),
        ("HGdesert", "HG_desert"),
        ("HG_desert_WP", "HG_Desert"),
        ("/Game/Mods/Desert/HG_desert.HG_desert", "HG_desert"),
        ("My Map2", "My_Map2_WP"),
        ("", "HG_desert"),
        ("Bad\nName", "HG_desert"),
        (long.as_str(), "HG_desert"),
    ] {
        assert_eq!(told(seen, launched), None, "{seen} and {launched}");
    }
}

#[test]
fn a_wrong_map_told_or_dismissed_before_this_app_was_reopened_is_not_told_again() {
    let (root, server, engine, posted) = read_server("map-told", State::Running, |_| {});
    let text = "Loaded The Island instead of HG_desert.";
    let hour_ago = Some(Local::now().timestamp() - 3600);
    let told = |engine: &Engine| lock(&engine.notices).list().iter().filter(|n| n.text == text).count();
    engine.tell_wrong_map(0, &server, text, 7, hour_ago);
    assert_eq!(told(&engine), 1);
    assert!(lock(&engine.notices).list()[0].read, "its check shows it too, so it counts once");
    assert!(within(Duration::from_secs(10), || has(&posted, text)));

    let reopened = scheduled(&server);
    lock(&reopened.notices).bring_back(&lock(&engine.notices).to_json()).unwrap();
    reopened.tell_wrong_map(0, &server, text, 7, hour_ago);
    assert_eq!(told(&reopened), 1);
    let next_run = Some(Local::now().timestamp() + 60);
    let key = crate::checks::wrong_map_notice(8, &server);
    {
        let mut notices = lock(&reopened.notices);
        notices.raise(&key, crate::notices::Tone::Bad, "Island", "island", text);
        notices.put_away(&key);
    }
    let before = told(&reopened);
    reopened.tell_wrong_map(0, &server, text, 8, next_run);
    assert_eq!(told(&reopened), before, "dismissed, and its row in Recent was cleared");
    reopened.tell_wrong_map(0, &server, text, 9, next_run);
    assert_eq!(told(&reopened), before + 1, "another run's is news");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_unknown_lobby_check_keeps_the_last_known_result() {
    use crate::eos::{Listing, Presence};
    let result = |presence| Listing {
        presence,
        others: Vec::new(),
        map: None,
    };
    let mut entry = crate::engine::Live::default();
    assert_eq!(super::record_listing(&mut entry, result(Presence::Listed)), Some(Presence::Listed));
    let unknown = || result(Presence::Unknown("Epic couldn't be reached".into()));
    assert!(super::record_listing(&mut entry, unknown()).is_some(), "a new reason is noted");
    assert!(
        super::record_listing(&mut entry, unknown()).is_none(),
        "the same reason isn't noted again"
    );
    assert_eq!(entry.listing.as_ref().map(|l| &l.presence), Some(&Presence::Listed), "still listed");
    assert_eq!(entry.listing_unknown.as_deref(), Some("Epic couldn't be reached"));
    assert!(super::record_listing(&mut entry, result(Presence::Listed)).is_none());
    assert!(entry.listing_unknown.is_none(), "a good check clears it");
    let mut fresh = crate::engine::Live::default();
    assert!(super::record_listing(&mut fresh, unknown()).is_some());
    assert!(
        matches!(fresh.listing.as_ref().map(|l| &l.presence), Some(Presence::Unknown(_))),
        "nothing known to keep"
    );
}

#[test]
fn keep_running_says_once_why_a_server_with_a_lost_password_stays_down() {
    let root = TestDir::new("hub-cfg01-keep");
    let server = Server {
        name: "Held".into(),
        endpoint: "held".into(),
        folder: root.to_string_lossy().into_owned(),
        auto_start: true,
        missing_secrets: vec!["admin password".into()],
        ..Server::default()
    };
    std::fs::create_dir_all(server.program().parent().unwrap()).unwrap();
    std::fs::write(server.program(), "").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    for _ in 0..3 {
        engine.auto_start(0, &server);
    }
    let told: Vec<String> = lock(&engine.notices).list().iter().map(|n| n.text.clone()).collect();
    assert!(told.len() == 1 && told[0].contains("admin password"), "{told:?}");
    assert_eq!(
        lock(&engine.toasts).iter().filter(|toast| toast.contains("admin password")).count(),
        1,
        "not once a tick"
    );
    assert!(
        engine.live()[0].auto_start_paused_until.is_none(),
        "and it starts as soon as the password is set"
    );
}

#[test]
fn the_update_badge_asks_steam_every_ten_minutes_not_every_minute() {
    assert!(
        super::update_check_wait(&Server::default()) >= Duration::from_secs(600),
        "auto update off"
    );
    assert!(
        super::update_check_wait(&Server {
            auto_update: true,
            ..Server::default()
        }) >= Duration::from_secs(600),
        "auto update on, no interval chosen"
    );
}

#[test]
fn a_build_answer_is_shared_for_a_minute() {
    // A fresh Windows runner may have less uptime than the cache lifetime.
    let at = Instant::now();
    let answer = Some("123".to_string());
    let cached = (at, answer.clone());
    assert_eq!(known_build(None, at), None);
    assert_eq!(known_build(Some(&cached), at), Some(answer.clone()));
    assert_eq!(known_build(Some(&cached), at + BUILD_FRESH), None);
    // Only an unchanged badge can use the older answer.
    let later = at + Duration::from_secs(61);
    assert_eq!(nothing_new(Some(&cached), Some("123"), "", later), answer);
    assert_eq!(
        nothing_new(Some(&cached), Some("122"), "", later),
        None,
        "an update is never announced on an old answer"
    );
    assert_eq!(nothing_new(Some(&cached), Some("123"), "rolled-back", later), None);
    assert_eq!(nothing_new(Some(&(at, None)), Some("123"), "", later), None, "no answer isn't one");
    assert_eq!(nothing_new(Some(&cached), Some("123"), "", at + BUILD_CHECK), None);
}

#[test]
fn a_log_read_ends_at_the_last_whole_line_unless_it_filled_the_limit() {
    assert_eq!(super::whole_lines_end(b"a\nb\nc"), Some(3));
    assert_eq!(super::whole_lines_end(b"partial"), None);
    let full = vec![b'x'; super::MAX_LOG_READ as usize];
    assert_eq!(super::whole_lines_end(&full), Some(full.len() - 1));
}

#[test]
fn only_a_changed_first_line_is_a_new_log() {
    assert!(!super::is_new_log(None, "old"));
    assert!(!super::is_new_log(Some(String::new()), "old"));
    assert!(!super::is_new_log(Some("old".to_string()), "old"));
    assert!(super::is_new_log(Some("new".to_string()), "old"));
    assert!(super::is_new_log(Some("new".to_string()), ""));
}

use super::*;

#[test]
fn only_a_server_that_never_got_going_counts_as_exiting_early() {
    let now = Some(Instant::now());
    assert!(exited_early(State::Starting, now));
    assert!(!exited_early(State::Running, now));
    assert!(!exited_early(State::Starting, None));
    assert!(!exited_early(
        State::Starting,
        Instant::now().checked_sub(NEW_LOG_WAIT + Duration::from_secs(1))
    ));
}

#[test]
fn only_real_changes_ask_for_a_restart_not_the_servers_own_boot_rewrite() {
    let root = TestDir::new("hub-boot");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.ini_dir()).unwrap();
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    let settings = server.ini_dir().join("GameUserSettings.ini");
    std::fs::write(&settings, "[A]\nRate=1\n").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].applied_line = launch::arguments(&server);
        live[0].applied_ini = [None, None];
    }
    std::fs::write(server.log_file(), "Server has completed startup and is now advertising for join.\n").unwrap();
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].state, State::Running);
    assert!(
        !checks::needs_restart(&server, &engine.live()[0]),
        "the boot rewrite is not a change"
    );

    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    File::options().write(true).open(&settings).unwrap().set_modified(later).unwrap();
    assert!(checks::needs_restart(&server, &engine.live()[0]), "an edit after boot still counts");

    engine.live()[0].applied_ini = launch::ini_stamps(&server);
    assert!(!checks::needs_restart(&server, &engine.live()[0]));
    server.pending_ini.push(["Game.ini".into(), "A".into(), "Rate".into(), "2".into()]);
    assert!(
        checks::needs_restart(&server, &engine.live()[0]),
        "a change saved during boot still counts"
    );
}

#[test]
fn a_slow_log_read_never_holds_up_the_window() {
    let root = TestDir::new("hub-slow-read");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    std::fs::write(
        server.log_file(),
        "Server has completed startup and is now advertising for join.
",
    )
    .unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Starting;
    let reader = {
        let (engine, server) = (engine.clone(), server.clone());
        std::thread::spawn(move || {
            SLOW_READ.set(Duration::from_secs(3));
            engine.tail_log(0, &server);
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let asked = Instant::now();
    drop(engine.live());
    drop(engine.config());
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "the window waited {:?} on a log read",
        asked.elapsed()
    );
    reader.join().unwrap();
    assert_eq!(engine.live()[0].state, State::Running, "the read still lands");
}

#[test]
fn the_log_being_written_is_the_one_followed_and_nothing_is_read_twice() {
    let root = TestDir::new("hub-follow");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let (first, second) = (server.log_file(), server.log_file().with_file_name("ShooterGame_2.log"));
    std::fs::create_dir_all(first.parent().unwrap()).unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Starting;
    let now = std::time::SystemTime::now();
    let age = |path: &Path, seconds: u64| {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(now - Duration::from_secs(seconds))
            .unwrap()
    };
    std::fs::write(&first, "2026.11.04_10.15.00: Rex (Bob): one\n").unwrap();
    age(&first, 60);
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].event_counts[6], 1);
    std::fs::write(&second, "2026.11.04_10.15.00: Rex (Bob): two\n").unwrap();
    age(&second, 30);
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].event_counts[6], 2, "the second log took over");
    age(&first, 10);
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].event_counts[6], 2, "going back must not repeat old lines");
}

/// The first line ASA writes to a log, as opened `ago` seconds back.
fn log_open_line(ago: i64) -> String {
    format!(
        "[2026.11.04-10.15.00:000][  0]Log file open, {}\n",
        (Local::now() - TimeDelta::seconds(ago)).format("%m/%d/%y %H:%M:%S")
    )
}

/// Two profiles on one install, `mine` starting a minute ago and its twin running.
fn shared_logs(name: &str) -> (PathBuf, Server, Arc<Engine>, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mine = Server {
        endpoint: "a".into(),
        folder: root.to_string_lossy().into_owned(),
        port: 7777,
        ..Server::default()
    };
    let twin = Server {
        endpoint: "b".into(),
        port: 7779,
        ..mine.clone()
    };
    let (first, second) = (mine.log_file(), mine.log_file().with_file_name("ShooterGame_2.log"));
    std::fs::create_dir_all(first.parent().unwrap()).unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![mine.clone(), twin],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].started = Instant::now().checked_sub(Duration::from_secs(60));
        live[1].state = State::Running;
    }
    (root, mine, engine, first, second)
}

fn age(path: &Path, seconds: u64) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn a_profile_sharing_the_install_never_reads_its_siblings_log() {
    let (root, mine, engine, first, second) = shared_logs("shared-log");
    engine.live()[1].log_path = first.clone();
    std::fs::write(&second, log_open_line(30) + "2026.11.04_10.15.00: Rex (Bob): mine\n").unwrap();
    age(&second, 60);
    // The twin's log is the newer one, as it is the one being written to most.
    std::fs::write(
        &first,
        log_open_line(10) + "2026.11.04_10.15.00: Rex (Bob): twin\n2026.11.04_10.15.01: Rex (Bob): twin\n",
    )
    .unwrap();
    engine.tail_log(0, &mine);
    assert_eq!(engine.live()[0].event_counts[6], 1, "only its own log was read");
    assert_eq!(engine.live()[0].log_path, second);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_twin_still_launching_or_written_another_way_still_shares_the_logs() {
    let (root, mine, engine, first, second) = shared_logs("twin-launching");
    // The same install, written in capitals with forward slashes, and its run not attached yet.
    let other_way = mine.folder.to_uppercase().replace('\\', "/");
    engine.config().servers[1].folder = other_way;
    {
        let mut live = engine.live();
        live[1].state = State::Starting;
        live[1].launching = true;
    }
    std::fs::write(&second, log_open_line(30) + "2026.11.04_10.15.00: Rex (Bob): mine\n").unwrap();
    age(&second, 60);
    // Opened since this run began, and newer: it may well be the twin's.
    std::fs::write(
        &first,
        log_open_line(10) + "2026.11.04_10.15.00: Rex (Bob): twin\n2026.11.04_10.15.01: Rex (Bob): twin\n",
    )
    .unwrap();
    engine.tail_log(0, &mine);
    assert_eq!(
        engine.live()[0].event_counts[6],
        0,
        "nothing can say which is its own, so neither is read"
    );
    assert!(engine.live()[0].log_path.as_os_str().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_log_claimed_through_another_path_to_the_install_is_seen_under_the_lock() {
    let root = TestDir::new("hub-log-junction");
    let install = root.join("Install");
    let mine = Server {
        endpoint: "a".into(),
        folder: install.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(mine.logs_dir()).unwrap();
    std::fs::write(mine.log_file(), "x").unwrap();
    let alias = root.join("Alias");
    assert!(crate::paths::junction(&alias, &install));
    let twin = Server {
        endpoint: "b".into(),
        folder: alias.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![mine.clone(), twin.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    assert_eq!(
        install_twins(&[(1, twin.folder.clone())], &mine),
        vec![1],
        "one install, reached another way"
    );
    // The twin follows the log through its own path to the install, resolved when it took it.
    {
        let mut live = engine.live();
        live[1].state = State::Running;
        live[1].log_path = twin.log_file();
        live[1].log_real = real_log(&twin.log_file());
    }
    let log = mine.log_file();
    assert!(
        claimed_by_twin(&engine.live(), [1], &log, &real_log(&log)),
        "the text differs, the file is the same"
    );
    std::fs::remove_dir(&alias).unwrap();
}

#[test]
fn a_log_a_sibling_may_have_opened_is_only_taken_when_held() {
    let (root, mine, engine, first, _) = shared_logs("contested-log");
    std::fs::write(&first, log_open_line(10)).unwrap();
    let began = run_began(&engine.live()[0]).unwrap();
    let none = Path::new("");
    assert_eq!(
        own_log(&mine, began, None, none, &[], &[]),
        Some(first.clone()),
        "no sibling could have opened it"
    );
    // A sibling following no log yet began before it was opened: claiming it could keep it from the sibling.
    let sibling = began + 20;
    assert_eq!(own_log(&mine, began, None, none, &[], &[sibling]), None);
    let held = File::open(&first).unwrap();
    assert_eq!(
        own_log(&mine, began, Some(std::process::id()), none, &[], &[sibling]),
        Some(first.clone()),
        "this run holds it open"
    );
    drop(held);
    assert_eq!(
        own_log(&mine, began, None, none, &[], &[began + 3600]),
        Some(first.clone()),
        "the sibling began after it was opened"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn with_a_sibling_waiting_only_the_holder_decides_whose_log_it_is() {
    let (root, mine, engine, first, second) = shared_logs("holder-decides");
    std::fs::write(&first, log_open_line(3600)).unwrap();
    std::fs::write(&second, log_open_line(10)).unwrap();
    let began = run_began(&engine.live()[0]).unwrap();
    let none = Path::new("");
    // A sibling not reconnected yet, start unknown: an older log lying about doesn't make the new one this run's.
    assert_eq!(own_log(&mine, began, None, none, &[], &[i64::MIN]), None);
    let held = File::open(&second).unwrap();
    let me = std::process::id();
    assert_eq!(
        own_log(&mine, began, Some(me), none, &[], &[i64::MIN]),
        Some(second.clone()),
        "this run holds it open"
    );
    // Already followed: kept while it fits, but given up while a sibling waits and another process holds it.
    let other = me.wrapping_add(1);
    assert_eq!(
        own_log(&mine, began, Some(other), &second, &[], &[]),
        Some(second.clone()),
        "no sibling waits"
    );
    assert_eq!(
        own_log(&mine, began, Some(other), &second, &[], &[began]),
        None,
        "the sibling's game holds it"
    );
    drop(held);
    assert_eq!(
        own_log(&mine, began, Some(other), &second, &[], &[began]),
        Some(second.clone()),
        "nobody holds it, so nothing says otherwise"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_lost_log_is_let_go_for_the_sibling() {
    let (root, mine, engine, first, _) = shared_logs("lost-log");
    // This run's game is a short-lived child; this test process stands in for the sibling's game.
    let mut child = std::process::Command::new("cmd")
        .args(["/c", "ping -n 6 127.0.0.1 >nul"])
        .spawn()
        .unwrap();
    std::fs::write(&first, log_open_line(0)).unwrap();
    let held = File::open(&first).unwrap();
    {
        let mut live = engine.live();
        live[0].process = Process::open(child.id());
        live[0].log_path = first.clone();
        live[0].log_real = real_log(&first);
        live[0].log_pos = 7;
        // The sibling follows no log yet, and began before the log was opened.
        live[1].started = Instant::now().checked_sub(Duration::from_secs(30));
    }
    engine.tail_log(0, &mine);
    drop(held);
    let _ = child.kill();
    let _ = child.wait();
    let live = engine.live();
    assert!(
        live[0].log_path.as_os_str().is_empty(),
        "the claim is given up, so the sibling can take it"
    );
    assert!(live[0].log_real.as_os_str().is_empty());
    assert_eq!(live[0].log_seen.get(&first), Some(&7), "where it got to is kept");
    drop(live);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_log_that_cant_be_dated_is_looked_at_again_only_after_a_while() {
    let root = TestDir::new("hub-undated-log");
    std::fs::create_dir_all(&root).unwrap();
    let log = root.join("ShooterGame.log");
    std::fs::write(&log, "not the game's first line\n").unwrap();
    assert_eq!(log_opened(&log), None);
    assert!(
        lock(&OPENED).get(&log).is_some_and(|(_, _, opened, _)| opened.is_none()),
        "kept, so it isn't opened every second"
    );
    // A first line still being written is not kept.
    let partial = root.join("ShooterGame_2.log");
    std::fs::write(&partial, "[2026.11.04").unwrap();
    assert_eq!(log_opened(&partial), None);
    assert!(!lock(&OPENED).contains_key(&partial));
}
#[test]
fn folder_keys_are_resolved_once_per_way_of_writing_them() {
    let root = TestDir::new("hub-folder-key");
    std::fs::create_dir_all(&root).unwrap();
    let key = folder_key(&root);
    #[cfg(windows)]
    assert_eq!(
        folder_key(Path::new(&format!("{}\\", root.to_string_lossy().to_uppercase()))),
        key,
        "case and an ending slash"
    );
    #[cfg(unix)]
    {
        assert_eq!(folder_key(&root.join("")), key);
        assert_ne!(folder_key(&root.join("Server")), folder_key(&root.join("server")));
        assert_ne!(folder_key(&root.join("server\\")), folder_key(&root.join("server")));
        let upper = root.join("Server/ShooterGame.log");
        let lower = root.join("server/ShooterGame.log");
        let slash = root.join("server\\/ShooterGame.log");
        let live = vec![crate::engine::Live {
            state: State::Running,
            log_path: upper.clone(),
            log_real: real_log(&upper),
            ..Default::default()
        }];
        assert!(!claimed_by_twin(&live, [0], &lower, &real_log(&lower)));
        assert!(!claimed_by_twin(&live, [0], &slash, &real_log(&slash)));
        assert!(claimed_by_twin(&live, [0], &upper, &real_log(&upper)));
    }
    assert!(
        lock(&RESOLVED).contains_key(&*root.to_string_lossy()),
        "kept, so the next look asks no disk"
    );
    let missing = root.join("not-made");
    let _ = folder_key(&missing);
    assert!(
        lock(&RESOLVED)
            .get(&*missing.to_string_lossy())
            .is_some_and(|(_, tried)| tried.is_some()),
        "one not made yet is looked at again later"
    );
    // A log's open time is read once per file, and again for one that has been made anew.
    let log = root.join("ShooterGame.log");
    std::fs::write(&log, log_open_line(100) + "a longer first run of the log\n").unwrap();
    let first_read = log_opened(&log).unwrap();
    assert!(lock(&OPENED).contains_key(&log));
    std::fs::write(&log, log_open_line(5)).unwrap();
    assert!(log_opened(&log).unwrap() > first_read, "shorter than seen, so read again");
}

#[cfg(windows)]
#[test]
fn a_log_opened_before_this_run_began_is_never_taken_for_its_own() {
    // ASA's log names no command line or port, so the twin's log isn't claimed or told apart by
    // what it says, only by being opened an hour before this run began.
    let (root, mine, engine, first, second) = shared_logs("older-log");
    // This run is this test's own process, which holds its log open, as the game holds its own:
    // the twin follows no log yet, so that is what says which is whose.
    engine.live()[0].process = Process::open(std::process::id());
    std::fs::write(&second, log_open_line(0) + "2026.11.04_10.15.00: Rex (Bob): mine\n").unwrap();
    age(&second, 60);
    std::fs::write(
        &first,
        log_open_line(3600) + "2026.11.04_10.15.00: Rex (Bob): twin\n2026.11.04_10.15.01: Rex (Bob): twin\n",
    )
    .unwrap();
    let held = File::open(&second).unwrap();
    engine.tail_log(0, &mine);
    drop(held);
    assert_eq!(engine.live()[0].event_counts[6], 1, "the twin's newer-written log was not read");
    assert_eq!(engine.live()[0].log_path, second);
    engine.live()[0].process = None;
    std::fs::write(&second, log_open_line(30)).unwrap();

    let began = run_began(&engine.live()[0]).unwrap();
    let none = Path::new("");
    assert_eq!(own_log(&mine, began, None, none, &[], &[]), Some(second.clone()));
    // Both opened since this run began, and nothing says which: none is read.
    std::fs::write(&first, log_open_line(10)).unwrap();
    assert_eq!(own_log(&mine, began, None, none, &[], &[]), None, "ambiguous, so nothing is read");
    assert_eq!(
        own_log(&mine, began, None, &first, &[], &[]),
        Some(first.clone()),
        "the one already followed stays"
    );
    assert_eq!(
        own_log(&mine, began, None, none, &[log_key(&second)], &[]),
        Some(first.clone()),
        "the other is claimed"
    );
    // The one this run's process holds open is its own.
    let held = File::open(&second).unwrap();
    assert_eq!(
        own_log(&mine, began, Some(std::process::id()), none, &[], &[]),
        Some(second.clone())
    );
    drop(held);
    // A log whose first line isn't the game's can't be dated, so it is never taken.
    std::fs::write(&second, "something else\n").unwrap();
    assert_eq!(own_log(&mine, began, None, none, &[log_key(&first)], &[]), None);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_last_runs_ready_record_never_counts_for_a_start_not_yet_launched() {
    let root = TestDir::new("hub-old-ready");
    let server = Server {
        endpoint: "a".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    // Left by the run before this app was reopened.
    std::fs::write(server.log_file(), "Server has completed startup and is now advertising for join.\n").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.reserve_start(0, &server).unwrap();
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].state, State::Starting, "the old record would cancel the start");
    assert_eq!(engine.live()[0].log_pos, 0, "nothing was taken from the old log");
}

#[test]
fn a_server_only_counts_as_silent_when_the_option_is_on() {
    let hour = Duration::from_secs(3600);
    assert!(!silent_too_long(hour, 0));
    assert!(!silent_too_long(Duration::from_secs(59), 1));
    assert!(silent_too_long(Duration::from_secs(60), 1));
}
use chrono::TimeZone;

#[test]
fn hand_set_restart_times_are_used() {
    let server = Server {
        auto_times: false,
        manual_times: vec!["06:00".into()],
        ..Server::default()
    };
    let now = Local.with_ymd_and_hms(2026, 11, 4, 1, 0, 0).unwrap();
    let restart = next_restart(&server, now, 15).unwrap();
    assert_eq!(restart, Local.with_ymd_and_hms(2026, 11, 4, 6, 0, 0).unwrap());
    assert_eq!(
        schedule::countdown_start(restart, 15),
        Local.with_ymd_and_hms(2026, 11, 4, 5, 45, 0).unwrap()
    );
}

#[test]
fn the_original_choice_lists_are_kept() {
    assert_eq!(
        (UPDATE_CHECK_CHOICES[0], UPDATE_CHECK_CHOICES[1], UPDATE_CHECK_CHOICES[23]),
        (60, 120, 1440)
    );
    assert_eq!(UPDATE_WARN_CHOICES, [0, 5, 10, 15, 20]);
    assert_eq!(STARTUP_TIMEOUT_CHOICES, [5, 10, 15, 20, 25, 30]);
}

#[test]
fn the_update_check_interval_only_applies_to_auto_updating_servers() {
    let mut server = Server {
        update_check_minutes: 180,
        ..Server::default()
    };
    assert_eq!(update_check_wait(&server), BUILD_CHECK, "auto update is off");
    server.auto_update = true;
    assert_eq!(update_check_wait(&server), Duration::from_secs(3 * 3600));
    server.update_check_minutes = 0;
    assert_eq!(update_check_wait(&server), BUILD_CHECK, "zero is the badge's own check");
    server.update_check_minutes = 5;
    assert_eq!(
        update_check_wait(&server),
        Duration::from_secs(3600),
        "never faster than the list allows"
    );
}

#[test]
fn a_start_is_stuck_only_past_its_limit_and_only_once() {
    let min = |m: u64| Some(Duration::from_secs(m * 60));
    assert!(startup_stuck(State::Starting, min(10), 10, false));
    assert!(!startup_stuck(State::Starting, min(9), 10, false), "not yet");
    assert!(!startup_stuck(State::Starting, min(30), 0, false), "off by default");
    assert!(!startup_stuck(State::Starting, min(30), 10, true), "already restarted once");
    assert!(!startup_stuck(State::Running, min(30), 10, false));
    assert!(!startup_stuck(State::Stopping, min(30), 10, false));
    assert!(!startup_stuck(State::Starting, None, 10, false));
}

#[test]
fn startup_progress_is_noted_once_a_minute_until_the_limit() {
    let secs = |s: u64| Some(Duration::from_secs(s));
    assert_eq!(startup_progress(State::Starting, secs(59), 10, false, 0), None, "not a minute yet");
    assert_eq!(startup_progress(State::Starting, secs(60), 10, false, 0), Some((1, 9)));
    assert_eq!(startup_progress(State::Starting, secs(119), 10, false, 1), None, "once per minute");
    assert_eq!(startup_progress(State::Starting, secs(120), 10, false, 1), Some((2, 8)));
    assert_eq!(
        startup_progress(State::Starting, secs(600), 10, false, 9),
        None,
        "the limit is the restart, not a note"
    );
    assert_eq!(startup_progress(State::Starting, secs(120), 0, false, 0), None, "the watch is off");
    assert_eq!(
        startup_progress(State::Starting, secs(120), 10, true, 0),
        None,
        "already restarted once"
    );
    assert_eq!(startup_progress(State::Running, secs(120), 10, false, 0), None);
    assert_eq!(startup_progress(State::Starting, None, 10, false, 0), None);
}

#[test]
fn a_reserved_launch_records_one_observation_at_game_ready() {
    let root = TestDir::new("hub-ready-history");
    let server = Server {
        endpoint: "timed".into(),
        folder: root.to_string_lossy().into_owned(),
        rcon_enabled: false,
        ..Server::default()
    };
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.reserve_start(0, &server).unwrap();
    {
        let mut live = engine.live();
        live[0].launching = false;
        live[0].started = Instant::now().checked_sub(Duration::from_secs(123));
        live[0].measure_load_peak(9 << 30);
    }
    for _ in 0..2 {
        logged(&server, "Server has completed startup and is now advertising for join.\n");
        engine.tail_log(0, &server);
        let live = engine.live();
        assert_eq!(live[0].state, State::Running);
        assert_eq!(live[0].load_peak, 9 << 30);
        assert_eq!(live[0].log.iter().filter(|line| line.contains("Startup history")).count(), 1);
    }
}

#[test]
fn startup_elapsed_is_logged_once_per_launch_and_never_from_adoption() {
    let root = TestDir::new("hub-ready-time");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let launched = Instant::now().checked_sub(Duration::from_secs(123)).unwrap_or_else(Instant::now);
    for (adopted, started, expected) in [
        (true, Some(launched), 0),
        (false, None, 0),
        (false, Some(launched), 1),
        (false, Some(Instant::now()), 2),
    ] {
        {
            let mut live = engine.live();
            let entry = &mut live[0];
            entry.run_generation += 1;
            entry.state = State::Starting;
            entry.adopted = adopted;
            entry.started = started;
            entry.event_counts = [0; 7];
        }
        for _ in 0..2 {
            logged(&server, "Server has completed startup and is now advertising for join.\n");
            engine.tail_log(0, &server);
            let live = engine.live();
            assert_eq!(live[0].state, State::Running);
            let notes = live[0].log.iter().filter(|line| line.ends_with("after launch"));
            assert_eq!(notes.count(), expected);
            assert_eq!(live[0].last_load.is_some(), expected > 0);
        }
    }
    if (123..180).contains(&launched.elapsed().as_secs()) {
        assert!(engine.live()[0].log.iter().any(|line| line.contains("Ready for players 2m ")));
    }
}

#[test]
fn startup_notes_reach_the_server_log_and_start_over_with_the_next_start() {
    let server = Server {
        startup_timeout_minutes: 10,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].started = Instant::now().checked_sub(Duration::from_secs(180));
    }
    engine.watch_startup(0, &server);
    engine.watch_startup(0, &server);
    let notes: Vec<String> = engine.live()[0].log.iter().filter(|l| l.contains("Starting: ")).cloned().collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].ends_with("Starting: 3 minute(s) so far, 7 left before it counts as stuck"));
    engine.live()[0].state = State::Running;
    engine.watch_startup(0, &server);
    assert_eq!(engine.live()[0].startup_noted, 0);
}

#[test]
fn the_timed_restart_warns_at_the_original_minutes() {
    assert_eq!(TIMED_WARNINGS, [30, 15, 10, 5, 4, 3, 2, 1]);
    assert_eq!(
        TIMED_COUNTDOWN_MINUTES, TIMED_WARNINGS[0],
        "the countdown starts at the first warning"
    );
    // The same steps the countdown walks through, from 30 minutes down.
    let marks = TIMED_WARNINGS.to_vec();
    let mut left = 30 * 60;
    let mut sent = vec![left / 60];
    while left > 60 {
        left -= schedule::next_warning(left, &marks);
        sent.push(left / 60);
    }
    assert_eq!(sent, [30, 15, 10, 5, 4, 3, 2, 1]);
}

#[test]
fn the_next_timed_restart_counts_whole_intervals_with_room_for_the_countdown() {
    let hours = |h: u64| Duration::from_secs(h * 3600);
    assert_eq!(timed_restart_after(Duration::ZERO, 0), None, "off");
    assert_eq!(timed_restart_after(Duration::ZERO, 1), Some(hours(1)));
    assert_eq!(timed_restart_after(Duration::ZERO, 6), Some(hours(6)));
    assert_eq!(
        timed_restart_after(Duration::ZERO, 99),
        Some(hours(24)),
        "held to the longest choice"
    );
    // Turned on or changed when the server has been up a while.
    assert_eq!(
        timed_restart_after(Duration::from_secs(5 * 3600 + 45 * 60), 6),
        Some(hours(12)),
        "the countdown would already have begun"
    );
    assert_eq!(
        timed_restart_after(Duration::from_secs(5 * 3600 + 30 * 60), 6),
        Some(hours(6)),
        "30 minutes still remain"
    );
    assert_eq!(timed_restart_after(hours(5), 6), Some(hours(6)));
    assert_eq!(timed_restart_after(hours(2), 1), Some(hours(3)));
    assert!(timed_countdown_due(Duration::from_secs(30 * 60)));
    assert!(timed_countdown_due(Duration::ZERO));
    assert!(!timed_countdown_due(Duration::from_secs(30 * 60 + 1)));
}

#[test]
fn the_countdown_label_is_hours_then_minutes_and_seconds() {
    assert_eq!(clock_text(Duration::from_secs(3 * 3600 + 5 * 60 + 9)), "03:05:09");
    assert_eq!(clock_text(Duration::from_secs(3600)), "01:00:00");
    assert_eq!(clock_text(Duration::from_secs(59 * 60 + 59)), "59:59");
    assert_eq!(clock_text(Duration::ZERO), "00:00");
}

fn timed_server(one_at_a_time: bool) -> (Arc<Engine>, Server) {
    let engine = two_servers(one_at_a_time);
    engine.config().servers[0].restart_every_hours = 2;
    let server = engine.server(0).unwrap();
    (engine, server)
}

#[test]
fn the_timed_restart_counts_from_when_the_server_runs_and_only_while_it_runs() {
    let (engine, server) = timed_server(false);
    engine.run_schedules(0, &server);
    assert!(
        engine.live()[0].timed_due.is_none() && engine.live()[0].timed_restart_in().is_none(),
        "stopped servers have no count"
    );
    engine.live()[0].state = State::Running;
    engine.run_schedules(0, &server);
    let left = engine.live()[0].timed_restart_in().unwrap();
    assert!(
        left > Duration::from_secs(2 * 3600 - 5) && left <= Duration::from_secs(2 * 3600),
        "{left:?}"
    );
    assert!(engine.live()[0].restart_wanted.is_none());
    // A different number re-times the count; turning it off clears it.
    engine.config().servers[0].restart_every_hours = 4;
    engine.run_schedules(0, &engine.server(0).unwrap());
    assert!(engine.live()[0].timed_restart_in().unwrap() > Duration::from_secs(3 * 3600));
    engine.config().servers[0].restart_every_hours = 0;
    engine.run_schedules(0, &engine.server(0).unwrap());
    assert!(engine.live()[0].timed_restart_in().is_none());
    // Going down ends it, and the next run starts the interval afresh.
    engine.config().servers[0].restart_every_hours = 2;
    let server = engine.server(0).unwrap();
    engine.run_schedules(0, &server);
    engine.live()[0].state = State::Stopped;
    engine.run_schedules(0, &server);
    assert!(engine.live()[0].timed_since.is_none() && engine.live()[0].timed_due.is_none());
}

#[test]
fn a_due_timed_restart_waits_for_its_turn_then_counts_down_as_a_timed_stop() {
    let (engine, server) = timed_server(true);
    engine.live()[0].state = State::Running;
    engine.run_schedules(0, &server);
    let due = (Instant::now() + Duration::from_secs(10 * 60), 2);
    engine.live()[0].timed_due = Some(due);
    // The other server holds the turn.
    assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    engine.run_schedules(0, &server);
    {
        let live = engine.live();
        assert_eq!(live[0].state, State::Running, "it waits");
        assert!(live[0].restart_wanted.is_some() && live[0].restart_timed && live[0].restart_blocked);
    }
    *lock(&engine.restart_hold) = None;
    engine.run_schedules(0, &server);
    let live = engine.live();
    assert_eq!(live[0].state, State::Stopping);
    assert!(live[0].restart_wanted.is_none() && !live[0].restart_timed);
    assert!(
        live[0].timed_since.is_none() && live[0].timed_due.is_none(),
        "a cancelled countdown must not restart at once"
    );
    assert!(live[0].log.iter().any(|l| l.contains("Restarting after running 2 hour(s)")));
    assert!(live[0].timed_restart_in().is_none(), "the count ends while it is stopping");
}

#[test]
fn switching_a_schedule_off_drops_its_restart_waiting_for_a_turn() {
    // Every N hours.
    let (engine, server) = timed_server(true);
    engine.live()[0].state = State::Running;
    engine.run_schedules(0, &server);
    engine.live()[0].timed_due = Some((Instant::now() + Duration::from_secs(60), 2));
    assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    engine.run_schedules(0, &server);
    assert!(engine.live()[0].restart_wanted.is_some(), "it waits for the other server");
    engine.config().servers[0].restart_every_hours = 0;
    *lock(&engine.restart_hold) = None;
    engine.run_schedules(0, &engine.server(0).unwrap());
    assert_eq!(engine.live()[0].state, State::Running, "switched off, so no restart");
    assert!(engine.live()[0].restart_wanted.is_none());

    // The time of day schedule.
    let (engine, _) = timed_server(true);
    engine.config().servers[0].restart_every_hours = 0;
    engine.config().servers[0].restart_enabled = true;
    engine.live()[0].state = State::Running;
    engine.live()[0].next_restart =
        Some(Local::now() + TimeDelta::minutes(i64::from(schedule::round_countdown(engine.restart_countdown()))) - TimeDelta::seconds(1));
    assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    engine.run_schedules(0, &engine.server(0).unwrap());
    assert!(engine.live()[0].restart_wanted.is_some(), "it waits for the other server");
    engine.config().servers[0].restart_enabled = false;
    *lock(&engine.restart_hold) = None;
    engine.run_schedules(0, &engine.server(0).unwrap());
    assert_eq!(engine.live()[0].state, State::Running, "switched off, so no restart");
    assert!(engine.live()[0].restart_wanted.is_none());
}

#[test]
fn a_time_of_day_restart_that_comes_first_takes_over_a_waiting_timed_one() {
    let (engine, server) = timed_server(true);
    engine.live()[0].state = State::Running;
    engine.run_schedules(0, &server);
    engine.live()[0].timed_due = Some((Instant::now() + Duration::from_secs(60), 2));
    assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    engine.run_schedules(0, &server);
    assert!(engine.live()[0].restart_timed);
    engine.live()[0].next_restart =
        Some(Local::now() + TimeDelta::minutes(i64::from(schedule::round_countdown(engine.restart_countdown()))) - TimeDelta::seconds(1));
    engine.config().servers[0].restart_enabled = true;
    engine.run_schedules(0, &engine.server(0).unwrap());
    assert!(!engine.live()[0].restart_timed, "now it is the scheduled restart that waits");
}

#[test]
fn a_changed_restart_day_drops_the_cached_restart() {
    let today = Local::now().date_naive().weekday().num_days_from_monday();
    let later = 1u8 << ((today + 3) % 7);
    let server = Server {
        restart_enabled: true,
        auto_times: true,
        restart_time: "04:00".into(),
        restarts_per_day: 1,
        restart_days: later,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.run_schedules(0, &server);
    let first = engine.live()[0].next_restart.expect("a restart is planned");
    // An earlier day is added, as when a wipe is set up for it.
    let edited = Server {
        restart_days: later | schedule::ALL_DAYS,
        ..server
    };
    engine.config().servers[0] = edited.clone();
    engine.run_schedules(0, &edited);
    let now = engine.live()[0].next_restart.expect("still planned");
    assert!(now < first, "the new day counts at once, not after the old time passes");
    assert_eq!(
        Some(now),
        next_restart(&edited, Local::now(), schedule::round_countdown(engine.restart_countdown()))
    );
}

#[test]
fn u09_warning_changes_move_only_the_countdown_not_the_restart() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        restart_enabled: true,
        auto_times: false,
        manual_times: vec!["04:00".into()],
        ..Server::default()
    };
    let sibling = Server {
        name: "Other".into(),
        endpoint: "other".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone(), sibling.clone()],
            one_restart_at_a_time: true,
            restart_countdown: 15,
            ..Default::default()
        },
        false,
    );
    let at = |hour, minute| Local.with_ymd_and_hms(2026, 11, 4, hour, minute, 0).unwrap();
    engine.live()[0].state = State::Running;
    assert!(engine.take_restart_turn(&sibling));
    engine.run_schedules_at(0, &server, at(2, 0));
    assert_eq!(
        restart_forecast(&server, engine.live().first(), at(2, 0), 15),
        Some((at(4, 0), at(3, 45)))
    );
    engine.config().restart_countdown = 62;
    assert_eq!(
        restart_forecast(&server, engine.live().first(), at(3, 20), 62),
        Some((at(4, 0), at(3, 0)))
    );
    // The new warning window already opened, but the pending stop keeps the 04:00 deadline.
    engine.run_schedules_at(0, &server, at(3, 20));
    let live = engine.live();
    assert!(live[0].restart_wanted.is_some() && live[0].restart_blocked);
    assert_eq!(live[0].scheduled_restart_due, Some(at(4, 0)));
}

#[test]
fn a_later_slot_does_not_move_a_restart_already_waiting_for_its_turn() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        restart_enabled: true,
        auto_times: false,
        manual_times: vec!["04:00".into(), "04:45".into()],
        ..Server::default()
    };
    let sibling = Server {
        name: "Other".into(),
        endpoint: "other".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone(), sibling.clone()],
            one_restart_at_a_time: true,
            restart_countdown: 60,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let at = |hour, minute| Local.with_ymd_and_hms(2026, 11, 4, hour, minute, 0).unwrap();
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].backup_target = Some((server.map.clone(), server.backups_dir()));
        live[0].next_backup = Some(Instant::now() + Duration::from_secs(3600));
    }
    assert!(engine.take_restart_turn(&sibling));
    engine.run_schedules_at(0, &server, at(2, 59));
    engine.run_schedules_at(0, &server, at(3, 0));
    assert_eq!(engine.live()[0].scheduled_restart_due, Some(at(4, 0)));
    assert_eq!(engine.live()[0].next_restart, Some(at(4, 45)));
    engine.run_schedules_at(0, &server, at(3, 45));
    let live = engine.live();
    assert!(live[0].restart_blocked);
    assert_eq!(
        live[0].scheduled_restart_due,
        Some(at(4, 0)),
        "the first restart keeps its 04:00 deadline"
    );
    assert!(live[0].next_restart.is_some_and(|next| next > at(4, 45)));
}

#[test]
fn message_edits_only_change_deadlines_for_the_affected_list_and_rows() {
    use crate::config::Message;
    let mut island = crate::engine::Live::default();
    let mut other = crate::engine::Live::default();
    let save = Message {
        text: "SaveWorld".into(),
        rcon: true,
        ..Default::default()
    };
    let reminder = Message {
        text: "Reminder".into(),
        ..Default::default()
    };
    let due = Local::now() + TimeDelta::minutes(1);
    assert!(sync_message_timers(&mut island, false, &[save.clone(), reminder.clone()]));
    assert!(sync_message_timers(&mut other, false, std::slice::from_ref(&save)));
    island.next_messages = vec![Some(due), Some(due)];
    other.next_messages = vec![Some(due)];
    let edited = Message {
        minutes: 90,
        ..save.clone()
    };
    assert!(!sync_message_timers(&mut island, false, &[reminder, edited]));
    assert_eq!(island.next_messages, [Some(due), None]);
    assert!(!sync_message_timers(&mut other, false, std::slice::from_ref(&save)));
    assert_eq!(other.next_messages, [Some(due)]);
    assert!(!sync_message_timers(&mut other, true, &[save]));
    assert_eq!(other.next_messages, [None]);
}

#[test]
fn a_restart_slept_through_is_skipped_not_run_hours_late() {
    let server = Server {
        restart_enabled: true,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].next_restart = Some(Local::now() - TimeDelta::hours(5));
    }
    engine.run_schedules(0, &server);
    let live = engine.live();
    assert!(live[0].restart_wanted.is_none(), "no restart five hours late");
    assert!(
        live[0].next_restart.is_some_and(|at| at > Local::now()),
        "the next one is still set"
    );
    assert!(live[0].log.iter().any(|l| l.contains("was missed")));
}

#[test]
fn a_stuck_start_is_restarted_once_and_remembered_until_it_comes_up() {
    let server = Server {
        startup_timeout_minutes: 5,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].started = Instant::now().checked_sub(Duration::from_secs(6 * 60));
    }
    engine.watch_startup(0, &server);
    assert!(engine.live()[0].startup_retry.is_some(), "the first timeout is acted on");
    assert_eq!(engine.live()[0].state, State::Stopping);
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
    }
    engine.watch_startup(0, &server);
    assert_eq!(engine.live()[0].state, State::Starting, "the second try is left alone");
    engine.live()[0].state = State::Running;
    engine.watch_startup(0, &server);
    assert!(engine.live()[0].startup_retry.is_none(), "coming up clears it");
}

#[test]
fn a_waiting_player_backup_is_not_queued_twice() {
    let job = |id: &str, joined: bool| PlayerJob {
        due: Instant::now(),
        saves: "s".into(),
        folder: "f".into(),
        server: "x".into(),
        owner: None,
        keep: 5,
        player: "Rex".into(),
        id: id.into(),
        joined,
        tries: 0,
    };
    let mut jobs = Vec::new();
    assert!(queue_player_job(&mut jobs, job("1", true)));
    assert!(!queue_player_job(&mut jobs, job("1", true)), "same player, same event");
    assert!(queue_player_job(&mut jobs, job("1", false)) && queue_player_job(&mut jobs, job("2", true)));
    assert_eq!(jobs.len(), 3);
}

#[test]
fn restart_all_one_at_a_time_gives_each_server_its_turn() {
    let engine = two_servers(true);
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
    }
    engine.restart_all(None, false);
    assert!(
        engine
            .live()
            .iter()
            .all(|l| l.bulk_restart.as_ref().is_some_and(|plan| !plan.update)),
        "both are lined up"
    );
    assert_eq!(engine.waiting_for(0), Some("restart"));
    let servers = engine.config().servers.clone();
    engine.run_bulk_restart(0, &servers[0]);
    engine.run_bulk_restart(1, &servers[1]);
    assert_eq!(engine.live()[0].state, State::Stopping, "the first one restarts");
    assert!(engine.live()[0].bulk_restart.is_none());
    assert_eq!(engine.live()[1].state, State::Running, "the second waits");
    assert!(engine.live()[1].bulk_restart.is_some() && engine.live()[1].restart_blocked);
    engine.cancel_restarts();
    assert!(
        engine.live()[1].bulk_restart.is_none(),
        "cancelling waiting restarts clears the line"
    );
}

#[test]
fn restart_all_without_the_option_counts_everyone_down_together() {
    let engine = two_servers(false);
    engine.live()[0].state = State::Running;
    engine.restart_all(None, false);
    assert_eq!(engine.live()[0].state, State::Stopping);
    assert_eq!(engine.live()[1].state, State::Stopped, "a stopped server is left alone");
    assert!(engine.live().iter().all(|l| l.bulk_restart.is_none()));
    assert_eq!(engine.waiting_for(0), Some("restart"));
}

#[test]
fn a_server_stopped_by_hand_leaves_the_restart_line() {
    let engine = two_servers(true);
    engine.live()[0].state = State::Running;
    engine.restart_all(None, false);
    engine.live()[0].state = State::Stopped;
    let server = engine.server(0).unwrap();
    engine.run_bulk_restart(0, &server);
    assert!(engine.live()[0].bulk_restart.is_none());
}

#[test]
fn counting_what_a_bulk_action_reaches() {
    let engine = two_servers(true);
    engine.config().servers[1].skip_multi = true;
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[1].state = State::Running;
    }
    assert_eq!(
        engine.count_in_states(None, &[State::Running, State::Starting]),
        1,
        "a server left out of all-servers actions isn't counted"
    );
    assert_eq!(engine.stopped_installed(None).len(), 0, "nothing is stopped");
}

fn two_servers(one_at_a_time: bool) -> Arc<Engine> {
    let servers = ["one", "two"].map(|name| Server {
        name: name.into(),
        folder: format!("C:/restart-turn-test/{name}"),
        ..Server::default()
    });
    Engine::new(
        crate::config::Config {
            servers: servers.to_vec(),
            one_restart_at_a_time: one_at_a_time,
            ..Default::default()
        },
        false,
    )
}

fn hold_for(engine: &Engine, index: usize, up: Option<Duration>) {
    let folder = engine.config().servers[index].folder.clone();
    let long_ago = Instant::now() - Duration::from_secs(60);
    *lock(&engine.restart_hold) = Some((folder, long_ago, up.map(|age| Instant::now() - age)));
}

#[test]
fn one_server_has_the_restart_turn_at_a_time() {
    let engine = two_servers(true);
    let (a, b) = (engine.server(0).unwrap(), engine.server(1).unwrap());
    assert!(engine.take_restart_turn(&a));
    assert!(!engine.take_restart_turn(&b), "the second waits");
    assert!(engine.take_restart_turn(&a), "the holder asking again keeps it");
    engine.config().one_restart_at_a_time = false;
    assert!(engine.take_restart_turn(&b), "with the option off nobody waits");
    engine.release_restart_hold();
    assert!(
        lock(&engine.restart_hold).is_none(),
        "turning the option off frees a turn already held"
    );
}

#[test]
fn a_stopped_server_never_takes_over_another_servers_process() {
    let row = |exact, explicit, lone| [exact, explicit, lone];
    let first = row(vec![], vec![25], vec![]);
    let sibling = row(vec![25], vec![], vec![]);
    assert_eq!(super::reconnect_assignments(&[first.clone(), sibling.clone()]), [None, Some(25)]);
    assert_eq!(super::reconnect_assignments(&[sibling, first]), [Some(25), None]);
    // With no saved record an unreadable shared copy gives neither profile an eligible edge.
    let unknown_shared = row(vec![], vec![], vec![]);
    assert_eq!(
        super::reconnect_assignments(&[unknown_shared.clone(), unknown_shared]),
        [None, None]
    );
    // Competing claims (including malformed duplicate records) aren't broken by list order.
    let exact = row(vec![25], vec![], vec![]);
    assert_eq!(super::reconnect_assignments(&[exact.clone(), exact]), [None, None]);
}

#[test]
fn the_epic_check_looks_for_the_runs_own_port_and_address() {
    let server = Server {
        port: 7777,
        multihome_ip: "10.0.0.5".into(),
        ..Server::default()
    };
    let public = || Some("203.0.113.9".to_string());
    // Started with launch options since removed: the run still listens where it was started.
    let run = launch::effective_line("TheIsland_WP?Port=7790?RCONEnabled=True -MultiHome=10.0.0.6", &server);
    assert_eq!(
        super::listing_target(public(), Some(&run), true, &server),
        Ok((vec!["203.0.113.9".to_string(), "10.0.0.6".to_string()], 7790))
    );
    // No run followed: the launch options as they are now.
    let custom = Server {
        extra_args: "?Port=7800 -MultiHome=0.0.0.0".into(),
        ..server.clone()
    };
    assert_eq!(
        super::listing_target(public(), Some(&run), false, &custom),
        Ok((vec!["203.0.113.9".to_string()], 7800))
    );
}

#[test]
fn guessed_binds_leave_the_epic_listing_unknown() {
    let server = Server {
        port: 7777,
        ..Server::default()
    };
    let guessed = launch::Effective {
        guessed: true,
        ..launch::effective(&server)
    };
    let found = super::listing_target(Some("203.0.113.9".into()), Some(&guessed), true, &server);
    assert!(
        found.as_ref().is_err_and(|why| why.contains("couldn't verify the port")),
        "{found:?}"
    );
}

#[test]
fn a_server_on_a_custom_game_port_is_taken_back() {
    let line = |port: u16| format!("\"C:\\a\\ArkAscendedServer.exe\" TheIsland_WP?Port={port}?RCONEnabled=True -log");
    let server = Server {
        port: 7777,
        extra_args: "?Port=7790".into(),
        ..Server::default()
    };
    let port = launch::effective(&server).port;
    let choose = |lines: &[String]| {
        let named = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| super::named_port(line) == Some(port))
            .map(|(i, _)| i as u32)
            .collect();
        super::reconnect_assignments(&[[vec![], named, vec![]]])[0]
    };
    assert_eq!(choose(&[line(7777), line(7790)]), Some(1));
    assert_eq!(choose(&[line(7777)]), None, "the profile's own port isn't what it was started on");
    assert_eq!(choose(&[line(7790), line(7790)]), None, "two on one port can't be told apart");
    assert_eq!(
        choose(&["x TheIsland_WP -port=7790".into()]),
        Some(0),
        "the flag form of the port counts"
    );
}

#[test]
fn the_restart_turn_belongs_to_one_server_even_when_a_folder_is_shared() {
    let engine = two_servers(true);
    {
        let mut config = engine.config();
        for (server, id) in config.servers.iter_mut().zip(["a", "b"]) {
            server.endpoint = id.into();
            server.folder = "C:/shared".into();
        }
    }
    let (a, b) = (engine.server(0).unwrap(), engine.server(1).unwrap());
    assert!(engine.take_restart_turn(&a));
    assert!(!engine.take_restart_turn(&b), "same folder, but not the same server");
    engine.live()[1].state = State::Stopping;
    hold_for_owner(&engine, "b");
    engine.release_restart_hold();
    assert!(
        lock(&engine.restart_hold).is_some(),
        "the holder is found by its id, not the first server in its folder"
    );
}

fn hold_for_owner(engine: &Engine, owner: &str) {
    *lock(&engine.restart_hold) = Some((owner.to_string(), Instant::now() - Duration::from_secs(60), None));
}

#[test]
fn a_holder_that_never_comes_back_gives_up_the_turn() {
    let engine = two_servers(true);
    // Stopped by hand, crashed or failed to start: nothing queued for it.
    engine.live()[0].state = State::Stopped;
    hold_for(&engine, 0, None);
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_some(), "the gap before the start isn't abandonment");
    hold_for(&engine, 0, Some(RESTART_ABANDONED + Duration::from_secs(1)));
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none());

    // Waiting in the queue for its start is still a restart under way.
    hold_for(&engine, 0, Some(RESTART_ABANDONED + Duration::from_secs(1)));
    lock(&engine.queue).push_back(Queued::UpdateStart(0, 0));
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_some());
    lock(&engine.queue).clear();

    // Stopping is under way, and a running holder lets go after the cool-down.
    engine.live()[0].state = State::Stopping;
    hold_for(&engine, 0, Some(RESTART_ABANDONED + Duration::from_secs(1)));
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).as_ref().is_some_and(|hold| hold.2.is_none()));
    engine.live()[0].state = State::Running;
    hold_for(&engine, 0, Some(RESTART_COOLDOWN + Duration::from_secs(1)));
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none());
}

#[test]
fn a_removed_holder_is_found_by_folder_and_released() {
    let engine = two_servers(true);
    hold_for(&engine, 1, None);
    engine.live()[1].state = State::Stopping;
    engine.config().servers.remove(0);
    engine.live().remove(0);
    engine.release_restart_hold();
    assert!(
        lock(&engine.restart_hold).is_some(),
        "the holder moved to index 0 and is still stopping"
    );
    engine.config().servers.clear();
    engine.live().clear();
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none());
}

#[test]
fn a_restart_that_never_went_ahead_does_not_leave_the_respawn_option_behind() {
    let engine = two_servers(true);
    let server = engine.server(0).unwrap();
    {
        let mut live = engine.live();
        live[0].state = State::Stopped;
        live[0].restart_wanted = Some(Instant::now());
        live[0].respawn_next_start = true;
    }
    engine.run_schedules(0, &server);
    assert!(engine.live()[0].restart_wanted.is_none() && !engine.live()[0].respawn_next_start);
    // Once the stop has begun the flag is wanted, and nothing here clears it.
    {
        let mut live = engine.live();
        live[0].state = State::Stopping;
        live[0].respawn_next_start = true;
    }
    engine.run_schedules(0, &server);
    assert!(engine.live()[0].respawn_next_start);
}

#[test]
fn memory_must_stay_over_the_limit_to_count() {
    let gb = 1u64 << 30;
    let mut over = 0;
    assert!(!memory_over_limit(100 * gb, 0, &mut over), "0 is off");
    for _ in 0..MEMORY_SAMPLES - 1 {
        assert!(!memory_over_limit(36 * gb, 35, &mut over));
    }
    assert!(memory_over_limit(36 * gb, 35, &mut over), "over for long enough");
    let mut over = 0;
    memory_over_limit(36 * gb, 35, &mut over);
    assert!(
        !memory_over_limit(35 * gb, 35, &mut over) && over == 0,
        "exactly at the limit is fine and starts again"
    );
}

#[test]
fn a_server_api_whose_install_failed_doesnt_stop_the_server_again() {
    assert!(api_wants_install("1.20", "1.19", None));
    assert!(!api_wants_install("1.20", "1.20", None), "already installed");
    assert!(
        !api_wants_install("1.20", "1.19", Some("1.20")),
        "its install failed, so no stop and restart at every retry"
    );
    assert!(api_wants_install("1.21", "1.19", Some("1.20")), "a newer one is tried");
}

#[test]
fn a_game_version_that_isnt_found_keeps_the_last_one_known() {
    let root = TestDir::new("hub-version-miss");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ark_version: "71.2".into(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), b"no version in here").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    engine.check_version(0, &server);
    within(Duration::from_secs(5), || !engine.version_busy.load(Ordering::Acquire));
    let stored = engine.server(0).unwrap();
    assert_ne!(stored.ark_version_stamp, 0, "this copy counts as read");
    assert_eq!(stored.ark_version, "71.2");
    // After a read error the file waits its turn, rather than being read again every second.
    engine.live()[0].version_retry = Some(Instant::now() + VERSION_RETRY);
    engine.check_version(
        0,
        &Server {
            ark_version_stamp: 0,
            ..stored
        },
    );
    assert!(!engine.version_busy.load(Ordering::Acquire));
}

fn club_ark(have: u64, latest: u64) -> ModUpdate {
    ModUpdate {
        id: 7,
        name: "Club ARK".into(),
        have,
        latest,
        date: "2026-11-16T10:00:00Z".into(),
        gone: false,
    }
}

fn step(kind: StepKind, run: Option<Instant>, update: &ModUpdate) -> (u64, ModStep) {
    (
        update.latest,
        ModStep {
            kind,
            run,
            update: update.clone(),
        },
    )
}

/// CurseForge still offering the newest file named, or 200 when none is.
fn scan(updates: Vec<ModUpdate>, installed: &[(u64, u64)]) -> crate::mods::ModScan {
    let offered = updates.iter().map(|update| update.latest).max().unwrap_or(200);
    scan_offering(updates, installed, &[(7, offered)])
}

fn scan_offering(updates: Vec<ModUpdate>, installed: &[(u64, u64)], offered: &[(u64, u64)]) -> crate::mods::ModScan {
    crate::mods::ModScan {
        updates,
        installed: installed.iter().copied().collect(),
        offered: offered.iter().copied().collect(),
        asked: Vec::new(),
    }
}

#[test]
fn a_mod_update_restarts_once_and_a_failed_one_is_said_once() {
    let update = club_ark(100, 200);
    let found = [update.clone()];
    let started = Instant::now().checked_sub(Duration::from_secs(600));
    let mut done = ModsDone::new();
    let act = |found: &[ModUpdate], done: &ModsDone, ready: bool, started: Option<Instant>| {
        mod_action(Some(found), done, ready, true, &[], started).1
    };
    assert_eq!(act(&found, &done, true, started), ModAction::Restart(vec![update.clone()]));
    assert_eq!(
        mod_action(None, &done, true, true, &[], started),
        (Vec::new(), ModAction::Nothing),
        "no answer does nothing"
    );
    assert_eq!(act(&[], &done, true, started), ModAction::Nothing, "nothing waiting");
    assert_eq!(
        act(&found, &done, false, started),
        ModAction::Nothing,
        "a server that isn't ready is left alone"
    );
    done.insert(7, step(StepKind::Restarted, started, &update));
    assert_eq!(
        act(&found, &done, true, started),
        ModAction::Nothing,
        "the same update isn't acted on again in the same run"
    );
    let next_run = Some(Instant::now());
    assert_eq!(
        act(&found, &done, true, next_run),
        ModAction::Stale(vec![update.clone()]),
        "restarted and still old"
    );
    done.insert(7, step(StepKind::Warned, next_run, &update));
    assert_eq!(
        act(&found, &done, true, next_run),
        ModAction::Nothing,
        "said once, and no restart loop"
    );
    let newer = club_ark(100, 300);
    assert_eq!(
        act(std::slice::from_ref(&newer), &done, true, next_run),
        ModAction::Restart(vec![newer]),
        "a newer file starts afresh"
    );
}

#[test]
fn with_the_toggle_off_a_mod_update_waits_and_is_said_once() {
    let update = club_ark(100, 200);
    let found = [update.clone()];
    let started = Instant::now().checked_sub(Duration::from_secs(600));
    let mut done = ModsDone::new();
    assert_eq!(
        mod_action(Some(&found), &done, true, false, &[], started).1,
        ModAction::Wait(vec![update.clone()])
    );
    done.insert(7, step(StepKind::Waited, started, &update));
    assert_eq!(mod_action(Some(&found), &done, true, false, &[], started).1, ModAction::Nothing);
    assert_eq!(
        mod_action(Some(&found), &done, true, true, &[], started).1,
        ModAction::Restart(vec![update]),
        "turning the toggle on restarts for it"
    );
}

#[test]
fn a_mod_curseforge_no_longer_offers_is_said_once_and_never_restarted_for() {
    let gone = ModUpdate {
        gone: true,
        latest: 0,
        date: String::new(),
        ..club_ark(100, 0)
    };
    let started = Instant::now().checked_sub(Duration::from_secs(600));
    let mut done = ModsDone::new();
    assert_eq!(
        mod_action(Some(std::slice::from_ref(&gone)), &done, true, true, &[], started),
        (vec![gone.clone()], ModAction::Nothing)
    );
    done.insert(7, step(StepKind::Warned, started, &gone));
    assert_eq!(
        mod_action(Some(&[gone]), &done, true, true, &[], started),
        (Vec::new(), ModAction::Nothing)
    );
}

#[test]
fn a_dev_mod_update_is_only_noted() {
    let update = club_ark(100, 200);
    let started = Instant::now().checked_sub(Duration::from_secs(600));
    assert_eq!(
        mod_action(Some(std::slice::from_ref(&update)), &ModsDone::new(), true, true, &[7], started).1,
        ModAction::Wait(vec![update])
    );
}

#[test]
fn a_mod_update_is_only_forgotten_once_its_file_is_proven_installed() {
    let run = Instant::now().checked_sub(Duration::from_secs(600));
    let next = Some(Instant::now());
    let restarted = step(StepKind::Restarted, run, &club_ark(100, 200)).1;
    assert!(
        still_pending(7, 200, &restarted, &scan(Vec::new(), &[]), next),
        "nothing proves the file is in, so a failed restart isn't tried again"
    );
    assert!(still_pending(7, 200, &restarted, &scan(Vec::new(), &[(7, 100)]), next));
    assert!(
        !still_pending(7, 200, &restarted, &scan(Vec::new(), &[(7, 200)]), next),
        "the new file is in"
    );
    assert!(
        still_pending(7, 200, &restarted, &scan(Vec::new(), &[(7, 200)]), run),
        "a shared library says so, but this run has the old file"
    );
    assert!(
        !still_pending(7, 200, &restarted, &scan(vec![club_ark(100, 300)], &[]), run),
        "a newer file starts afresh"
    );
}

#[test]
fn a_server_sharing_its_install_still_restarts_for_an_update_found_in_its_run() {
    let update = club_ark(100, 200);
    let run = Instant::now().checked_sub(Duration::from_secs(600));
    let done = ModsDone::from([(7, step(StepKind::Waited, run, &update))]);
    assert_eq!(
        mod_action(Some(&[]), &done, true, true, &[], run).1,
        ModAction::Restart(vec![update]),
        "the other server's restart updated the shared library"
    );
    assert_eq!(
        mod_action(Some(&[]), &done, true, true, &[], Some(Instant::now())).1,
        ModAction::Nothing,
        "a later run has loaded it"
    );
}

fn mod_server(one_at_a_time: bool) -> (Arc<Engine>, Server, Instant) {
    let engine = two_servers(one_at_a_time);
    {
        let mut config = engine.config();
        config.servers[0].auto_managed_mods = true;
        config.servers[0].restart_on_mod_update = true;
    }
    let server = engine.server(0).unwrap();
    let mut live = engine.live();
    live[0].state = State::Running;
    let started = Instant::now();
    live[0].started = Some(started);
    drop(live);
    (engine, server, started + MOD_CHECK_SETTLE)
}

fn kind_of(engine: &Engine) -> Option<(u64, StepKind)> {
    engine.live()[0].mod_updates.get(&7).map(|(latest, step)| (*latest, step.kind))
}

#[test]
fn a_lobby_round_leaves_out_servers_still_in_their_first_wait() {
    let now = Instant::now();
    let running = |next: Option<Instant>, listed: bool| crate::engine::Live {
        state: State::Running,
        next_listing: next,
        listing: listed.then(|| eos::Listing {
            presence: eos::Presence::Listed,
            others: vec![],
            map: None,
        }),
        ..crate::engine::Live::default()
    };
    assert!(
        super::listing_wanted(&running(Some(now + LISTING_GAP), true), now),
        "a checked server is refreshed with the rest"
    );
    assert!(super::listing_wanted(&running(Some(now), false), now), "its first wait is over");
    assert!(
        !super::listing_wanted(&running(Some(now + LISTING_FIRST_WAIT), false), now),
        "Epic may not list it yet"
    );
    assert!(!super::listing_wanted(&running(None, false), now), "not looked after yet");
    assert!(!super::listing_wanted(
        &crate::engine::Live {
            state: State::Stopped,
            ..running(Some(now), true)
        },
        now
    ));
}

#[test]
fn a_first_known_address_and_check_now_bring_lobby_checks_forward() {
    let engine = two_servers(false);
    let later = Instant::now() + LISTING_GAP;
    {
        let mut live = engine.live();
        live[0].listing = Some(eos::Listing {
            presence: eos::Presence::Unknown("this PC's public address isn't known yet".into()),
            others: vec![],
            map: None,
        });
        live[1].listing = Some(eos::Listing {
            presence: eos::Presence::Listed,
            others: vec![],
            map: None,
        });
        for entry in live.iter_mut() {
            entry.next_listing = Some(later);
        }
    }
    engine.listing_checks_after_address();
    assert!(
        engine.live()[0].next_listing.is_some_and(|at| at <= Instant::now()),
        "the check that couldn't tell goes again"
    );
    assert_eq!(engine.live()[1].next_listing, Some(later), "a known result waits for its round");
    let first_wait = Instant::now() + LISTING_FIRST_WAIT;
    {
        let mut live = engine.live();
        live[1].state = State::Running;
        live[1].listing = None;
        live[1].next_listing = Some(first_wait);
    }
    // No Epic connection, so nothing is sent: only the first wait ending is seen.
    engine.config().eos_client_id = "incomplete".into();
    engine.check_listing_now(1);
    assert!(
        engine.live()[1].next_listing.is_some_and(|at| at < first_wait),
        "Check now doesn't wait out the first 5 seconds"
    );
}

#[test]
fn mod_polls_use_the_default_connection_or_a_personal_key() {
    let engine = two_servers(false);
    // A missing test library stops the worker before any network request.
    let dir = TestDir::new("hub-mod-poll");
    engine.config().servers[0].folder = dir.to_string_lossy().into_owned();
    let server = engine.server(0).unwrap();
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].started = Some(Instant::now() - MOD_CHECK_SETTLE);
        live[0].applied_line = "TheIsland_WP?listen -mods=1 -automanagedmods".into();
    }
    for key in ["", "  ", "personal"] {
        engine.live()[0].next_mod_check = None;
        engine.config().curseforge_key = key.into();
        engine.check_mod_updates(0, &server);
        assert_eq!(
            engine.live()[0].next_mod_check.is_some(),
            cfg!(asa_client) || !key.trim().is_empty()
        );
        assert!(within(Duration::from_secs(5), || Arc::strong_count(&engine) == 1));
    }
}

#[test]
fn one_curseforge_answer_brings_the_other_servers_checks_forward() {
    let engine = two_servers(false);
    let later = Instant::now() + MOD_CHECK_EVERY;
    for (entry, id) in engine.live().iter_mut().zip([1, 2]) {
        entry.next_mod_check = Some(later);
        entry.applied_line = format!("TheIsland_WP?listen -mods={id} -automanagedmods");
    }
    engine.mod_checks_due_now(0, &[1, 2]);
    let live = engine.live();
    assert_eq!(live[0].next_mod_check, Some(later), "the server that asked keeps its own round");
    assert!(
        live[1].next_mod_check.is_some_and(|at| at <= Instant::now()),
        "the other reads the fresh answer on the next tick"
    );
    drop(live);
    engine.live()[1].next_mod_check = None;
    engine.mod_checks_due_now(0, &[1, 2]);
    assert_eq!(engine.live()[1].next_mod_check, None, "a server never checked isn't given a time");
}

#[test]
fn reg_a_mod_answer_only_wakes_servers_that_load_a_mod_it_fetched() {
    let engine = two_servers(false);
    let later = Instant::now() + MOD_CHECK_EVERY;
    for (entry, id) in engine.live().iter_mut().zip([1, 2]) {
        entry.next_mod_check = Some(later);
        entry.applied_line = format!("TheIsland_WP?listen -mods={id} -automanagedmods");
    }
    // Server 0's look fetched only its own mod; server 1's answer was already fresh.
    engine.mod_checks_due_now(0, &[1]);
    assert_eq!(
        engine.live()[1].next_mod_check,
        Some(later),
        "nothing new for it, so it keeps its round"
    );
}

#[test]
fn reg_a_lobby_round_that_already_ran_isnt_started_again() {
    let engine = two_servers(false);
    for server in engine.config().servers.iter_mut() {
        server.session_name = "Lobby test".into();
    }
    let later = Instant::now() + LISTING_GAP;
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
        entry.listing = Some(eos::Listing {
            presence: eos::Presence::Listed,
            others: vec![],
            map: None,
        });
        entry.next_listing = Some(later);
    }
    // A second caller saw the round due, but the first one has already answered and booked the next.
    engine.ask_epic();
    assert!(
        engine
            .live()
            .iter()
            .all(|entry| entry.next_listing == Some(later) && !entry.listing_checking),
        "no second round in the same five minutes"
    );
    // One server due still takes the others along. No public address, so nothing is sent.
    engine.live()[1].next_listing = Some(Instant::now());
    engine.ask_epic();
    assert!(
        engine.live().iter().all(|entry| entry.next_listing.is_some_and(|at| at > later)),
        "the batch still covers every listed server"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.listing_busy.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_mod_restart_waits_for_its_turn_when_restarts_go_one_at_a_time() {
    let (engine, server, checked_at) = mod_server(true);
    hold_for(&engine, 1, None);
    engine.act_on_mod_updates(0, &server, Ok(scan(vec![club_ark(100, 200)], &[])), &[], checked_at);
    assert_eq!(engine.live()[0].state, State::Running, "another server has the turn");
    assert_eq!(kind_of(&engine), Some((200, StepKind::Waited)));
    assert!(engine.live()[0]
        .next_mod_check
        .is_some_and(|at| at <= Instant::now() + MOD_TURN_RETRY));
    engine.act_on_mod_updates(0, &server, Ok(scan(vec![club_ark(100, 200)], &[])), &[], checked_at);
    assert_eq!(said(&engine, "waiting for another server's restart"), 1, "said once");
    *lock(&engine.restart_hold) = None;
    engine.act_on_mod_updates(0, &server, Ok(scan(vec![club_ark(100, 200)], &[])), &[], checked_at);
    assert_eq!(engine.live()[0].state, State::Stopping, "its turn came");
    assert_eq!(kind_of(&engine), Some((200, StepKind::Restarted)));
}

#[test]
fn a_mod_restart_refused_for_a_held_server_gives_back_its_turn_and_isnt_said_again() {
    let (engine, _, checked_at) = mod_server(true);
    engine.config().servers[0].missing_secrets.push("The join password".into());
    let server = engine.server(0).unwrap();
    for _ in 0..3 {
        engine.act_on_mod_updates(0, &server, Ok(scan(vec![club_ark(100, 200)], &[])), &[], checked_at);
        assert!(lock(&engine.restart_hold).is_none(), "another server's restart isn't kept waiting");
    }
    assert_eq!(engine.live()[0].state, State::Running);
    assert_eq!(kind_of(&engine), Some((200, StepKind::Waited)), "the update is still waiting");
    assert_eq!(lock(&engine.toasts).iter().filter(|t| t.contains("join password")).count(), 1);
    // Any other refusal gives the turn back, too.
    engine.config().servers[0].missing_secrets.clear();
    let server = engine.server(0).unwrap();
    let run = engine.live()[0].started;
    engine.live()[0].bulk_restart = Some(crate::engine::BulkRestart::new(false));
    assert!(engine.take_restart_turn(&server));
    assert!(!engine.restart_for_mods(0, &server, 5, run));
    assert!(lock(&engine.restart_hold).is_none());
}

#[test]
fn a_held_server_over_its_memory_limit_isnt_asked_to_restart_again_and_again() {
    let mut held = Server {
        memory_restart_gb: 1,
        missing_secrets: vec!["The join password".into()],
        ..Server::default()
    };
    let mut entry = crate::engine::Live {
        state: State::Running,
        memory: 2 << 30,
        ..Default::default()
    };
    for _ in 0..50 {
        assert!(!wants_memory_restart(&mut entry, &held));
    }
    held.missing_secrets.clear();
    assert!(
        (0..50).any(|_| wants_memory_restart(&mut entry, &held)),
        "and as before once it isn't"
    );
}

#[test]
fn a_waiting_restart_all_keeps_its_update_and_loads_the_mod() {
    let (engine, server, checked_at) = mod_server(true);
    engine.live()[0].bulk_restart = Some(crate::engine::BulkRestart::new(true));
    engine.act_on_mod_updates(0, &server, Ok(scan(vec![club_ark(100, 200)], &[])), &[], checked_at);
    assert_eq!(engine.live()[0].state, State::Running);
    assert!(engine.live()[0].bulk_restart.is_some());
    assert_eq!(said(&engine, "Mod update waiting"), 1);
}

#[test]
fn a_failed_read_forgets_nothing() {
    let (engine, server, checked_at) = mod_server(false);
    let run = engine.live()[0].started;
    engine.live()[0].mod_updates.insert(
        7,
        step(
            StepKind::Restarted,
            run.and_then(|at| at.checked_sub(Duration::from_secs(60))),
            &club_ark(100, 200),
        ),
    );
    engine.act_on_mod_updates(0, &server, Err("the game's mod library couldn't be read".into()), &[], checked_at);
    assert_eq!(kind_of(&engine), Some((200, StepKind::Restarted)));
    assert_eq!(engine.live()[0].state, State::Running);
}

#[test]
fn a_file_curseforge_withdrew_is_no_longer_waited_for() {
    let run = Instant::now().checked_sub(Duration::from_secs(600));
    let update = club_ark(100, 200);
    let waited = step(StepKind::Waited, run, &update).1;
    assert!(still_pending(7, 200, &waited, &scan_offering(Vec::new(), &[], &[(7, 200)]), run));
    assert!(
        !still_pending(7, 200, &waited, &scan_offering(Vec::new(), &[], &[(7, 100)]), run),
        "rolled back to an older file"
    );
    assert!(
        !still_pending(7, 200, &waited, &scan_offering(Vec::new(), &[], &[]), run),
        "no released file offered"
    );
    let (engine, server, checked_at) = mod_server(false);
    let run = engine.live()[0].started;
    engine.live()[0].mod_updates.insert(7, step(StepKind::Waited, run, &update));
    engine.act_on_mod_updates(0, &server, Ok(scan_offering(Vec::new(), &[], &[(7, 100)])), &[], checked_at);
    assert_eq!(engine.live()[0].state, State::Running, "nothing replayed");
    assert_eq!(kind_of(&engine), None);
}

#[test]
fn a_mod_restart_is_only_reserved_for_the_run_looked_at_with_no_restart_all_waiting() {
    let run = Instant::now().checked_sub(Duration::from_secs(600));
    let mut entry = crate::engine::Live {
        state: State::Running,
        started: run,
        ..Default::default()
    };
    assert!(mod_restart_allowed(&entry, run));
    assert!(!mod_restart_allowed(&entry, Some(Instant::now())), "started again since the look");
    entry.bulk_restart = Some(crate::engine::BulkRestart::new(true));
    assert!(!mod_restart_allowed(&entry, run), "Restart all with update wins");
    entry.bulk_restart = None;
    entry.state = State::Stopping;
    assert!(!mod_restart_allowed(&entry, run));
    let (engine, _, _) = mod_server(false);
    assert!(!engine.stop_if(0, 5, MOD_REASON, After::Restart, |_| false));
    assert_eq!(engine.live()[0].state, State::Running, "a refused reservation stops nothing");
}

#[test]
fn a_server_sharing_the_install_is_told_of_the_update_a_restart_loads() {
    let (engine, server, checked_at) = mod_server(false);
    engine.config().servers[1].folder.clone_from(&server.folder);
    let twin_run = Some(Instant::now());
    {
        let mut live = engine.live();
        live[1].state = State::Running;
        live[1].started = twin_run;
    }
    engine.act_on_mod_updates(0, &server, Ok(scan(vec![club_ark(100, 200)], &[])), &[], checked_at);
    assert_eq!(kind_of(&engine), Some((200, StepKind::Restarted)));
    let live = engine.live();
    let (latest, told) = live[1].mod_updates.get(&7).expect("the twin is told");
    assert_eq!((*latest, told.kind, told.run), (200, StepKind::Waited, twin_run));
}

#[test]
fn a_planned_restart_close_by_loads_the_mod_instead() {
    assert!(
        planned_restart_soon(Some(Duration::from_secs(14 * 60)), 5),
        "within the countdown and 10 minutes"
    );
    assert!(!planned_restart_soon(Some(Duration::from_secs(16 * 60)), 5));
    assert!(!planned_restart_soon(None, 5), "nothing planned");
}

#[test]
fn mods_are_only_looked_at_on_a_settled_running_server() {
    let start = Instant::now();
    let settled = start + MOD_CHECK_SETTLE;
    assert!(mod_check_ready(State::Running, false, Some(start), settled));
    assert!(!mod_check_ready(State::Stopping, false, Some(start), settled));
    assert!(!mod_check_ready(State::Running, true, Some(start), settled), "backing up");
    assert!(
        !mod_check_ready(State::Running, false, Some(start), settled - Duration::from_nanos(1)),
        "the library may still be half written"
    );
    assert!(!mod_check_ready(State::Running, false, None, settled));
}

#[test]
fn update_checks_wait_while_an_update_is_running_or_queued() {
    let engine = two_servers(false);
    assert!(!engine.update_busy());
    lock(&engine.queue).push_back(Queued::UpdateStart(1, 0));
    assert!(engine.update_busy(), "servers queued for an update are already covered");
    lock(&engine.queue).clear();
    lock(&engine.queue).push_back(Queued::Start(1));
    assert!(!engine.update_busy());
    engine.cache_busy.store(true, Ordering::Release);
    assert!(engine.update_busy(), "a download in the background");
    engine.cache_busy.store(false, Ordering::Release);
    engine.live()[0].state = State::Updating;
    assert!(engine.update_busy());
}

#[test]
fn a_settings_backup_never_prunes_another_servers_in_a_shared_folder() {
    let root = TestDir::new("hub-shared-settings");
    let backups = root.join("backups").to_string_lossy().into_owned();
    let server = |name: &str| Server {
        name: name.into(),
        endpoint: name.into(),
        folder: root.join(name).to_string_lossy().into_owned(),
        backup_dir: backups.clone(),
        settings_backup: true,
        settings_backup_keep: 1,
        ..Server::default()
    };
    let (a, b) = (server("a"), server("b"));
    let shared = b.backups_dir().join(backup::SETTINGS_FOLDER);
    std::fs::create_dir_all(&shared).unwrap();
    let theirs = shared.join(backup::settings_name(Local::now() - TimeDelta::days(1)));
    std::fs::write(&theirs, "a's settings").unwrap();
    std::fs::create_dir_all(b.ini_dir()).unwrap();
    for file in ["Game.ini", "GameUserSettings.ini"] {
        std::fs::write(b.ini_dir().join(file), "[x]").unwrap();
    }
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![a, b.clone()],
            ..Default::default()
        },
        false,
    );
    engine.live()[1].next_settings_backup = Some(Instant::now() - Duration::from_secs(1));
    engine.back_up_settings(1, &b);
    let deadline = Instant::now() + Duration::from_secs(60);
    while backup::list_settings(&shared).len() < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(200));
    assert_eq!(backup::list_settings(&shared).len(), 2, "the new one is made beside it");
    assert!(theirs.exists(), "the other server's settings backup stays");
}
#[test]
fn a_held_server_gets_no_timed_settings_backup_until_let_go() {
    let root = TestDir::new("hub-held-settings");
    let server = Server {
        folder: root.join("server").to_string_lossy().into_owned(),
        backup_dir: root.join("backups").to_string_lossy().into_owned(),
        settings_backup: true,
        ..Server::default()
    };
    std::fs::create_dir_all(server.ini_dir()).unwrap();
    for file in ["Game.ini", "GameUserSettings.ini"] {
        std::fs::write(server.ini_dir().join(file), "[x]").unwrap();
    }
    let folder = server.backups_dir().join(backup::SETTINGS_FOLDER);
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            ..Default::default()
        },
        false,
    );
    // Held, as while its folder is being moved.
    engine.live()[0].state = State::Busy;
    engine.live()[0].next_settings_backup = Some(Instant::now() - Duration::from_secs(1));
    engine.back_up_settings(0, &server);
    thread::sleep(Duration::from_millis(500));
    assert!(backup::list_settings(&folder).is_empty(), "nothing written while held");
    engine.live()[0].state = State::Stopped;
    engine.back_up_settings(0, &server);
    let deadline = Instant::now() + Duration::from_secs(60);
    while backup::list_settings(&folder).is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(backup::list_settings(&folder).len(), 1, "the one that was due runs once let go");
}

#[test]
fn a_queued_update_binds_its_waiters_as_it_leaves_the_queue() {
    // Any file stands in for SteamCMD, as nothing here runs it.
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![
        Server {
            folder: "C:/hub-p-a".into(),
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            folder: "C:/hub-p-b".into(),
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        crate::config::Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[1].state = State::Updating;
    let (done, result) = std::sync::mpsc::channel();
    assert_eq!(
        engine.update_as(0, Some("a"), false, Some(done)),
        Ok(crate::engine::Outcome::Queued)
    );
    // Its turn comes, but the server was started meanwhile, so the update is refused.
    engine.live()[1].state = State::Stopped;
    engine.live()[0].state = State::Running;
    // A start waiting for memory ahead of this independent update must keep its place.
    engine.start_available.store(0, Ordering::Relaxed);
    lock(&engine.queue).push_front(Queued::Start(1));
    engine.pump_queue();
    assert_eq!(engine.queued(), 1);
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::Start(1))));
    assert_eq!(result.try_recv(), Ok(false), "the waiter bound as it left hears this job's refusal");
    assert!(lock(&engine.update_waiters).is_empty(), "no one is left unbound");
}

#[test]
fn a_timed_backup_that_cannot_begin_is_reported_loudly() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: "C:\\Ark\\Island".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].applied_line = launch::arguments(&server);
        live[0].recovery_run = crate::engine::RunFiles::capture(&server, &live[0].applied_line);
        live[0].next_backup = Instant::now().checked_sub(Duration::from_secs(1));
        live[0].backing_up = true;
    }
    let profile = engine.backup_profile(0, "island").unwrap();
    engine.live()[0].backup_target = Some((profile.map.clone(), profile.backups_dir()));
    let before = Instant::now();
    engine.run_schedules_at(0, &server, Local::now());
    assert_eq!(bad_toasts(&engine), 0, "another task in the way is only waited out");
    let warning = engine.live()[0].backup_warning_at.unwrap();
    let delay = Duration::from_secs(10 * 60);
    assert!((before + delay..=Instant::now() + delay).contains(&warning));
    assert!(
        engine.live()[0]
            .next_backup
            .is_some_and(|next| next < Instant::now() + Duration::from_secs(120)),
        "it is tried again soon, not a period later"
    );
    for _ in 0..2 {
        let mut live = engine.live();
        // A new Windows runner may have less uptime than the warning delay.
        live[0].backup_warning_at = Some(Instant::now());
        live[0].next_backup = Instant::now().checked_sub(Duration::from_secs(1));
        drop(live);
        engine.run_schedules_at(0, &server, Local::now());
    }
    let notices = lock(&engine.notices);
    assert!(
        notices
            .list()
            .iter()
            .any(|n| n.tone == crate::notices::Tone::Bad && n.server == "Island"),
        "a timed backup still missed reaches the bell"
    );
    drop(notices);
    assert_eq!(bad_toasts(&engine), 1, "once for the streak");
}

fn tries_again(engine: &Engine) -> bool {
    engine.live()[0].log.iter().any(|line| line.contains("tries again"))
}

#[test]
fn a_run_whose_files_are_unknown_says_it_gets_no_timed_backups() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: "C:\\Ark\\Island".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].run_binds = Some(launch::Effective {
            guessed: true,
            ..launch::effective(&server)
        });
    }
    engine.run_schedules_at(0, &server, Local::now());
    engine.run_schedules_at(0, &server, Local::now());
    assert_eq!(bad_toasts(&engine), 1);
}

#[test]
fn retries_keep_the_restart_turn() {
    let engine = two_servers(true);
    engine.config().servers[0].endpoint = "one".into();
    let worker = engine.clone();
    let start = std::thread::spawn(move || worker.queued_start(0, Some("one".into()), Some(false)));
    assert!(within(Duration::from_secs(5), || tries_again(&engine)));
    let owner = restart_owner(&engine.server(0).unwrap());
    *lock(&engine.restart_hold) = Some((
        owner,
        Instant::now(),
        Some(Instant::now() - RESTART_ABANDONED - Duration::from_secs(1)),
    ));
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_some(), "its restart is still being tried");
    start.join().unwrap();
    assert!(within(Duration::from_secs(5), || bad_toasts(&engine) == 1));
    if let Some(hold) = lock(&engine.restart_hold).as_mut() {
        hold.2 = Some(Instant::now() - RESTART_ABANDONED - Duration::from_secs(1));
    }
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none(), "given up, it lets the next one go");
}

#[test]
fn a_refused_start_does_not_hold_up_the_queue() {
    let engine = two_servers(false);
    engine.config().servers[0].endpoint = "one".into();
    lock(&engine.queue).push_back(Queued::Start(0));
    engine.pump_queue();
    assert!(within(Duration::from_secs(5), || tries_again(&engine)));
    assert!(
        within(Duration::from_millis(150), || !engine.queue_busy.load(Ordering::Relaxed)),
        "the next in line needn't wait for the retries"
    );
    assert_eq!(engine.waiting_for(0), Some("start"), "it shows as waiting, so it can be called off");
    assert!(within(Duration::from_secs(5), || bad_toasts(&engine) == 1));
}

#[test]
fn a_keep_running_start_that_fails_is_reported_once_until_one_works() {
    let root = TestDir::new("hub-auto-start");
    // An empty program file with a settings folder where the settings file goes, so each start is refused.
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: root.to_string_lossy().into_owned(),
        cluster_dir: root.join("cluster").to_string_lossy().into_owned(),
        auto_start: true,
        firewall_rule: false,
        lock_ini: false,
        rcon_enabled: false,
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), "").unwrap();
    std::fs::create_dir_all(server.ini_dir().join("GameUserSettings.ini")).unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    for _ in 0..2 {
        let mut live = engine.live();
        live[0].offline_since = Instant::now().checked_sub(AUTO_START_DELAY + Duration::from_secs(1));
        live[0].auto_start_paused_until = None;
        drop(live);
        *lock(&engine.last_auto_start) = None;
        engine.auto_start(0, &server);
        within(Duration::from_secs(3), || bad_toasts(&engine) > 0);
        std::thread::sleep(Duration::from_millis(1500));
    }
    assert_eq!(bad_toasts(&engine), 1);
}

#[test]
fn a_server_held_for_its_password_is_told_once_and_starts_once_released() {
    let root = TestDir::new("hub-held-start");
    let server = Server {
        name: "Held".into(),
        endpoint: "held".into(),
        folder: root.to_string_lossy().into_owned(),
        cluster_dir: root.join("cluster").to_string_lossy().into_owned(),
        auto_start: true,
        firewall_rule: false,
        lock_ini: false,
        rcon_enabled: false,
        missing_secrets: vec![crate::config::JOIN_PASSWORD.into()],
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), "").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            one_restart_at_a_time: true,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let pause = Instant::now() + Duration::from_secs(7 * 24 * 3600);
    engine.live()[0].auto_start_paused_until = Some(pause);
    assert!(engine.take_restart_turn(&server));
    lock(&engine.queue).push_back(Queued::Restart(0));
    engine.pump_queue();
    assert!(
        within(Duration::from_secs(5), || !engine.queue_busy.load(Ordering::Relaxed)),
        "the queue goes on"
    );
    assert!(
        engine.live()[0].start_retry.is_none() && engine.waiting_for(0).is_none() && engine.queued() == 0,
        "no retry is left"
    );
    assert_eq!(engine.live()[0].auto_start_paused_until, Some(pause), "the pause is as it was");
    if let Some(hold) = lock(&engine.restart_hold).as_mut() {
        hold.2 = Some(Instant::now() - RESTART_ABANDONED - Duration::from_secs(1));
    }
    engine.release_restart_hold();
    assert!(
        lock(&engine.restart_hold).is_none(),
        "nor is the next server's restart kept waiting"
    );
    // Keep running finds it down on every pass and adds nothing.
    engine.live()[0].auto_start_paused_until = None;
    let pass = || {
        engine.live()[0].offline_since = Instant::now().checked_sub(AUTO_START_DELAY + Duration::from_secs(1));
        engine.auto_start(0, &engine.server(0).unwrap());
    };
    (0..3).for_each(|_| pass());
    let told: Vec<String> = lock(&engine.notices).list().iter().map(|n| n.text.clone()).collect();
    assert!(
        told.len() == 1 && told[0].contains("join password"),
        "one alert, naming the password: {told:?}"
    );
    assert!(!tries_again(&engine), "and no retries");
    // Set again, the very next pass tries it (an empty program here, so it is refused and tried again).
    engine.config().servers[0].server_password = "new".into();
    pass();
    assert!(within(Duration::from_secs(5), || tries_again(&engine)), "it starts at once");
    engine.cancel_queue();
}

#[cfg(windows)]
#[test]
fn a_crash_is_told_once_and_an_outside_stop_while_starting_is_none() {
    let root = std::env::temp_dir().join(format!("hub-crash-once-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dead = || {
        let mut child = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
        let process = crate::process::Process::open(child.id()).unwrap();
        child.wait().unwrap();
        process
    };
    let link = format!("http://{}/hook", listener.local_addr().unwrap());
    let crashed = Server {
        name: "Crashed".into(),
        endpoint: "crashed".into(),
        webhook_url: link,
        ..Server::default()
    };
    let closed = Server {
        name: "Closed".into(),
        endpoint: "closed".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(closed.log_file().parent().unwrap()).unwrap();
    std::fs::write(closed.log_file(), "Closing by request\n").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![crashed.clone(), closed.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[1].state = State::Starting;
        live[1].applied_line = launch::arguments(&closed);
        live.iter_mut().for_each(|entry| entry.process = Some(dead()));
    }
    engine.tail_log(1, &closed);
    engine.watch_process(0, &crashed);
    engine.watch_process(1, &closed);
    assert_eq!(engine.live()[1].state, State::Stopped);
    let rows = |name: &str| {
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.server == name)
            .map(|n| n.tone)
            .collect::<Vec<_>>()
    };
    assert_eq!(rows("Crashed"), [crate::notices::Tone::Bad], "one row for one crash");
    assert_eq!(
        rows("Closed"),
        [crate::notices::Tone::Info],
        "asked to close from outside, so no crash"
    );
    let began = Instant::now();
    let mut posts = 0;
    while began.elapsed() < Duration::from_secs(2) {
        match listener.accept() {
            Ok(_) => posts += 1,
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert_eq!(posts, 1, "one post for one crash");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_run_whose_files_cant_be_located_is_reported_once() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: "C:\\Ark\\Island".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].run_binds = Some(launch::Effective {
            guessed: true,
            ..launch::effective(&server)
        });
    }
    let told = || lock(&engine.toasts).iter().filter(|t| t.text.contains("no timed backups")).count();
    engine.run_schedules_at(0, &server, Local::now());
    engine.run_schedules_at(0, &server, Local::now());
    assert_eq!(told(), 1, "said, and once for the run");
    engine.live()[0].state = State::Stopped;
    engine.run_schedules_at(0, &server, Local::now());
    engine.live()[0].state = State::Running;
    engine.live()[0].run_generation += 1;
    engine.run_schedules_at(0, &server, Local::now());
    assert_eq!(told(), 2, "the next run says so too");
}

#[test]
fn servers_started_together_back_up_a_minute_apart() {
    let server = |id: &str| Server {
        name: id.into(),
        endpoint: id.into(),
        folder: format!("C:\\Ark\\{id}"),
        ..Server::default()
    };
    let servers = vec![server("a"), server("b")];
    let engine = Engine::new(
        crate::config::Config {
            servers: servers.clone(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let next = |due: bool| -> Vec<Instant> {
        for (index, server) in servers.iter().enumerate() {
            {
                let mut live = engine.live();
                let entry = &mut live[index];
                entry.state = State::Running;
                entry.started = Some(Instant::now());
                entry.applied_line = launch::arguments(server);
                entry.recovery_run = crate::engine::RunFiles::capture(server, &entry.applied_line);
                entry.next_backup = due.then(|| Instant::now().checked_sub(Duration::from_secs(1))).flatten();
            }
            let profile = engine.backup_profile(index, &server.endpoint).unwrap();
            let target = (profile.map.clone(), profile.backups_dir());
            {
                let mut live = engine.live();
                live[index].backup_target = Some(target.clone());
                // Looked for, and no backup was found.
                live[index].backup_scanned = Some((target, None));
            }
            engine.run_schedules_at(index, server, Local::now());
        }
        engine.live().iter().map(|entry| entry.next_backup.unwrap()).collect()
    };
    for due in [true, false] {
        let at = next(due);
        assert!(
            at[1].duration_since(at[0]) >= Duration::from_secs(50),
            "due {due}: both zip their worlds at once"
        );
    }
}

#[cfg(windows)]
#[test]
fn low4_an_outside_shutdown_keeps_its_row_and_a_stop_here_adds_none() {
    let dead = || {
        let mut child = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
        let process = crate::process::Process::open(child.id()).unwrap();
        child.wait().unwrap();
        process
    };
    let root = std::env::temp_dir().join(format!("hub-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for here in [false, true] {
        let server = Server {
            name: "Closed".into(),
            endpoint: "closed".into(),
            folder: root.join(here.to_string()).to_string_lossy().into_owned(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
        std::fs::write(server.log_file(), "Closing by request\n").unwrap();
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        {
            let mut live = engine.live();
            // A stop here has the server stopping before its log says so.
            live[0].state = if here { State::Stopping } else { State::Running };
            live[0].started = Instant::now().checked_sub(Duration::from_secs(3600));
            live[0].applied_line = launch::arguments(&server);
            live[0].process = Some(dead());
        }
        engine.tail_log(0, &server);
        assert_eq!(engine.state_of(0), Some(State::Stopping));
        engine.watch_process(0, &server);
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        let rows: Vec<_> = lock(&engine.notices).list().iter().map(|n| n.tone).collect();
        assert_eq!(rows, if here { vec![] } else { vec![crate::notices::Tone::Info] });
    }
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_running_server_that_exits_unasked_is_reported_as_a_crash() {
    let dead = || {
        let mut child = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
        let process = crate::process::Process::open(child.id()).unwrap();
        child.wait().unwrap();
        process
    };
    let named = |name: &str| Server {
        name: name.into(),
        endpoint: name.into(),
        ..Server::default()
    };
    let servers = vec![named("Crashed"), named("Stopping"), named("Killed")];
    let engine = Engine::new(
        crate::config::Config {
            servers: servers.clone(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        for (entry, state) in live.iter_mut().zip([State::Running, State::Stopping, State::Running]) {
            entry.state = state;
            entry.process = Some(dead());
        }
    }
    engine.kill(2);
    for (index, server) in servers.iter().enumerate() {
        engine.watch_process(index, server);
    }
    let notices = lock(&engine.notices);
    let bad = |name: &str| {
        notices
            .list()
            .iter()
            .any(|n| n.server == name && n.tone == crate::notices::Tone::Bad)
    };
    assert!(
        notices
            .list()
            .iter()
            .any(|n| n.server == "Crashed" && n.tone == crate::notices::Tone::Bad && n.text.starts_with("Crashed after ")),
        "a crash is not an orderly stop"
    );
    assert!(!bad("Stopping"), "a stop that was asked for is no crash");
    assert!(!bad("Killed"), "nor is a force stop");
}

/// A process that has already ended, as a server's is just after it went down.
#[cfg(windows)]
fn ended_process() -> Process {
    let mut child = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
    let process = Process::open(child.id()).unwrap();
    child.wait().unwrap();
    process
}

/// `ago` back from now, or None on a PC that hasn't been up that long.
fn since(ago: Duration) -> Option<Instant> {
    Instant::now().checked_sub(ago)
}

fn bad_notice(engine: &Engine, text: &str) -> bool {
    lock(&engine.notices)
        .list()
        .iter()
        .any(|n| n.tone == crate::notices::Tone::Bad && n.text.contains(text))
}

#[test]
fn a_group_restart_off_the_queue_waits_without_holding_it() {
    let engine = two_servers(true);
    let endpoints = ["a", "b"].map(str::to_string);
    engine
        .config()
        .servers
        .iter_mut()
        .zip(&endpoints)
        .for_each(|(s, id)| s.endpoint.clone_from(id));
    engine.pretend_session_ending.store(true, Ordering::SeqCst);
    // Taken off the queue just before Windows began.
    engine.queued_start(0, Some("a".into()), Some(true));
    assert!(
        engine.live()[0].start_retry.is_some_and(|(_, waits)| waits) && !engine.queue_busy.load(Ordering::Relaxed),
        "it waits on a thread of its own"
    );
    assert_eq!(
        engine.waiting_for(0),
        Some("start"),
        "which Update all's turn and the restart turn still see"
    );
    // The rest keep their places, the pending one too.
    lock(&engine.queue).push_back(Queued::UpdateStart(1, 0));
    lock(&engine.pending_restarts).push(1);
    for _ in 0..3 {
        engine.pump_queue();
    }
    assert_eq!((lock(&engine.queue).len(), lock(&engine.pending_restarts).clone()), (1, vec![1]));
    engine.cancel_queue();
    assert!(
        engine.live()[0].start_retry.is_none() && lock(&engine.queue).is_empty(),
        "and all of it can be called off"
    );
}

#[test]
fn the_queue_keeps_its_turns_while_the_session_ends() {
    let engine = two_servers(false);
    lock(&engine.queue).extend([Queued::Start(0), Queued::Update(1, false)]);
    engine.pretend_session_ending.store(true, Ordering::SeqCst);
    engine.pump_queue();
    assert_eq!(lock(&engine.queue).len(), 2, "it was started into the shutdown");
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    engine.pump_queue();
    assert_eq!(lock(&engine.queue).len(), 1, "and it goes on by itself, one at a time");
}

#[cfg(windows)]
#[test]
fn servers_ended_with_the_session_are_no_crash_and_come_back_if_it_is_called_off() {
    let root = TestDir::new("hub-session-exit");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let link = format!("http://{}/hook", listener.local_addr().unwrap());
    let server = Server {
        name: "Ended".into(),
        endpoint: "ended".into(),
        auto_start: true,
        firewall_rule: false,
        webhook_url: link,
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.program(), "").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let ended = |state: State| {
        let mut live = engine.live();
        live[0].state = state;
        live[0].process = Some(ended_process());
        live[0].started = Some(Instant::now());
        live[0].exit_asked = false;
        drop(live);
        engine.watch_process(0, &server);
    };
    engine.pretend_session_ending.store(true, Ordering::SeqCst);
    for state in [State::Running, State::Starting, State::Running] {
        ended(state);
        let live = engine.live();
        assert_eq!(
            (live[0].state, live[0].quick_deaths, live[0].auto_start_paused_until),
            (State::Stopped, 0, None),
            "{state:?}: no quick death and no pause"
        );
    }
    assert!(lock(&engine.notices).list().is_empty(), "no crash is told");
    // Keep running leaves it, however long it has been down.
    let Some(long_ago) = since(Duration::from_secs(3600)) else { return };
    engine.live()[0].offline_since = Some(long_ago);
    engine.auto_start(0, &server);
    assert!(
        engine.live()[0].auto_start_paused_until.is_none() && lock(&engine.last_auto_start).is_none(),
        "nor is it started again"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(listener.accept().is_err(), "nothing was posted");
    // Called off: the wait begins afresh, and then Keep running has it again.
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    engine.auto_start(0, &server);
    assert!(engine.live()[0].offline_since.is_some_and(|at| at > long_ago) && lock(&engine.last_auto_start).is_none());
    engine.live()[0].offline_since = Some(long_ago);
    engine.auto_start(0, &server);
    assert!(lock(&engine.last_auto_start).is_some(), "started again");
    // And a crash is one again.
    ended(State::Running);
    assert!(bad_notice(&engine, "Crashed after"));
}

#[cfg(windows)]
#[test]
fn a_server_that_ended_with_a_session_that_went_on_is_told_once() {
    let root = TestDir::new("hub-fr3");
    let named = |name: &str, auto_start: bool| Server {
        name: name.into(),
        endpoint: name.into(),
        auto_start,
        folder: root.join(name).to_string_lossy().into_owned(),
        ..Server::default()
    };
    let servers = vec![
        named("down", false),
        named("kept", true),
        named("planned", false),
        named("closed", false),
        named("stopped", false),
        named("started", false),
    ];
    let engine = Engine::new(
        crate::config::Config {
            servers: servers.clone(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.pretend_session_ending.store(true, Ordering::SeqCst);
    for (index, server) in servers.iter().enumerate() {
        {
            let mut live = engine.live();
            live[index].state = if server.name == "stopped" {
                State::Stopping
            } else {
                State::Running
            };
            live[index].process = Some(ended_process());
            live[index].started = Instant::now().checked_sub(Duration::from_secs(3600));
            live[index].applied_line = launch::arguments(server);
        }
        // Windows asked its game to close, which it did. A stop here says so in the log too.
        if ["closed", "stopped"].contains(&server.name.as_str()) {
            std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
            std::fs::write(server.log_file(), "Closing by request\n").unwrap();
        }
        // The log is read first in each tick.
        engine.tail_log(index, server);
        assert_eq!(
            engine.state_of(index) == Some(State::Stopping),
            ["closed", "stopped"].contains(&server.name.as_str())
        );
        engine.watch_process(index, server);
    }
    lock(&engine.queue).push_back(Queued::Start(2));
    engine.tell_ended_with_session();
    assert!(lock(&engine.notices).list().is_empty(), "not while the session ends");
    engine.live()[5].state = State::Starting;
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    let told = || {
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.tone == crate::notices::Tone::Bad && n.text.contains("still down"))
            .map(|n| n.server.clone())
            .collect::<Vec<_>>()
    };
    engine.tell_ended_with_session();
    let mut first = told();
    first.sort();
    assert_eq!(first, ["closed", "down"], "nothing brings those two back");
    engine.live()[5].state = State::Stopped;
    lock(&engine.queue).clear();
    engine.tell_ended_with_session();
    assert_eq!(told().len(), 2, "told once, and the others not at all");
}

#[test]
fn the_end_of_the_session_is_looked_at_each_tick() {
    let server = Server {
        name: "down".into(),
        endpoint: "down".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].ended_with_session = true;
    let mut supervisor = Supervisor::default();
    supervisor.dispatch(&engine, Instant::now(), None);
    wait_for(supervisor.reporting.as_ref().unwrap());
    assert!(bad_notice(&engine, "still down"));
}

#[cfg(windows)]
#[test]
fn a_server_that_keeps_dying_is_backed_off_then_only_tried_now_and_then() {
    let server = Server {
        name: "Loop".into(),
        endpoint: "loop".into(),
        auto_start: true,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    // As if auto start had started it and it died `lived` into its run. Minutes held back, if any.
    let died = |state: State, lived: Duration| {
        {
            let mut live = engine.live();
            live[0].state = state;
            live[0].process = Some(ended_process());
            live[0].started = since(lived);
            live[0].auto_start_paused_until = None;
        }
        engine.watch_process(0, &server);
        let until = engine.live()[0].auto_start_paused_until;
        until.map(|at| (at.saturating_duration_since(Instant::now()).as_secs_f64() / 60.0).round() as u64)
    };
    let wait = engine.failed_start_wait().as_secs() / 60;
    assert_eq!(
        died(State::Starting, Duration::from_secs(5)),
        None,
        "one crash is started again at once"
    );
    // Going down soon after coming up counts the same as never coming up.
    assert_eq!(
        died(State::Running, Duration::from_secs(60)),
        Some(wait),
        "the second waits as a failed start does"
    );
    assert_eq!(died(State::Starting, Duration::from_secs(300)), Some(wait * 2));
    assert_eq!(died(State::Starting, Duration::from_secs(5)), Some(wait * 4));
    assert!(!bad_notice(&engine, "The next tries are 180 minutes apart"));
    // As if the last was told long enough ago for another to be news.
    lock(&engine.notices).clear();
    assert_eq!(
        died(State::Starting, Duration::from_secs(5)),
        Some(180),
        "from the fifth in a row it is tried every 3 hours, never left for good"
    );
    assert!(bad_notice(&engine, "The next tries are 180 minutes apart"), "and it is said loudly");
    lock(&engine.notices).clear();
    for _ in 0..3 {
        assert_eq!(died(State::Starting, Duration::from_secs(5)), Some(180));
    }
    assert!(lock(&engine.notices).list().is_empty(), "once");
    assert!(
        engine.live()[0].log.iter().any(|line| line.contains("8 times in a row")),
        "its console has each"
    );
    if since(Duration::from_secs(20 * 60)).is_some() {
        assert_eq!(
            died(State::Running, Duration::from_secs(20 * 60)),
            None,
            "a run that settled ends the streak"
        );
        assert_eq!(died(State::Starting, Duration::from_secs(5)), None);
    }
    // Never for a server that isn't kept running.
    let manual = Server {
        auto_start: false,
        ..server.clone()
    };
    for _ in 0..3 {
        {
            let mut live = engine.live();
            live[0].state = State::Starting;
            live[0].process = Some(ended_process());
            live[0].auto_start_paused_until = None;
        }
        engine.watch_process(0, &manual);
    }
    assert!(engine.live()[0].auto_start_paused_until.is_none());
}

#[test]
fn a_server_stuck_in_starting_gives_up_the_restart_turn() {
    let engine = two_servers(true);
    let Some(long_ago) = since(Duration::from_secs(31 * 60)) else {
        return;
    };
    engine.live()[0].state = State::Starting;
    engine.live()[0].started = since(Duration::from_secs(10 * 60));
    hold_for(&engine, 0, None);
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_some(), "ten minutes is still a start under way");
    // A limit of its own counts instead once its one retry has run into it too.
    engine.config().servers[0].startup_timeout_minutes = 5;
    engine.live()[0].startup_retry = since(Duration::from_secs(11 * 60));
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none(), "past its own startup limit");
    engine.live()[0].startup_retry = None;
    engine.config().servers[0].startup_timeout_minutes = 0;
    engine.live()[0].started = Some(long_ago);
    hold_for(&engine, 0, None);
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none(), "half an hour of Starting is stuck");
    assert!(bad_notice(&engine, "next server"), "and it is said");
}

#[test]
fn a_start_about_to_be_retried_keeps_the_restart_turn() {
    let engine = two_servers(true);
    let (Some(first), Some(long_ago)) = (since(Duration::from_secs(6 * 60)), since(Duration::from_secs(46 * 60))) else {
        return;
    };
    let server = {
        let mut config = engine.config();
        config.servers[0].startup_timeout_minutes = 5;
        config.servers[0].clone()
    };
    engine.live()[0].state = State::Starting;
    engine.live()[0].started = Some(first);
    hold_for(&engine, 0, None);
    // As a tick does: the turn is looked at before the server.
    engine.release_restart_hold();
    assert!(
        lock(&engine.restart_hold).is_some(),
        "the next server would go down while this one is still being restarted"
    );
    // Marked for its retry, its stop not begun yet: the run that timed out is still the one looked at.
    engine.live()[0].startup_retry = Some(Instant::now());
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_some(), "nor between the two");
    assert!(!bad_notice(&engine, "next server"), "nothing failed yet");
    engine.live()[0].startup_retry = None;
    engine.watch_startup(0, &server);
    assert!(engine.live()[0].startup_retry.is_some(), "retried once at the limit");
    // A longer limit than the usual one is the limit either way.
    engine.config().servers[0].startup_timeout_minutes = 60;
    engine.live()[0].startup_retry = None;
    engine.live()[0].state = State::Starting;
    engine.live()[0].started = Some(long_ago);
    hold_for(&engine, 0, None);
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_some());
}

#[test]
fn a_restart_stuck_in_any_other_state_gives_up_the_turn() {
    let engine = two_servers(true);
    let Some(long_ago) = since(Duration::from_secs(95 * 60)) else {
        return;
    };
    let folder = engine.config().servers[0].folder.clone();
    for state in [State::Stopping, State::Busy] {
        engine.live()[0].state = state;
        engine.live()[0].in_countdown = true;
        *lock(&engine.restart_hold) = Some((folder.clone(), long_ago, None));
        engine.release_restart_hold();
        assert!(lock(&engine.restart_hold).is_some(), "a countdown under way is no stuck restart");
        engine.live()[0].in_countdown = false;
        engine.release_restart_hold();
        assert!(lock(&engine.restart_hold).is_none(), "{state:?} for over an hour");
    }
}

#[test]
fn a_slow_update_keeps_the_restart_turn() {
    let engine = two_servers(true);
    let Some(long_ago) = since(Duration::from_secs(95 * 60)) else {
        return;
    };
    let folder = engine.config().servers[0].folder.clone();
    let held = |what: &str| {
        *lock(&engine.restart_hold) = Some((folder.clone(), long_ago, None));
        engine.release_restart_hold();
        assert!(
            lock(&engine.restart_hold).is_some(),
            "{what}: another server going down would not help"
        );
    };
    for state in [State::Updating, State::Installing] {
        engine.live()[0].state = state;
        held("a slow SteamCMD");
    }
    // It took that long, and the start after it has only just begun.
    engine.live()[0].state = State::Starting;
    engine.live()[0].started = Some(Instant::now());
    held("a start just begun");
    engine.live()[0].started = None;
    held("a start being launched");
    engine.live()[0].state = State::Stopped;
    lock(&engine.queue).push_back(Queued::UpdateStart(0, 0));
    held("waiting in the queue");
    engine.live()[0].state = State::Stopping;
    held("stopping with its update queued");
}

/// A server whose restart, `minutes` from now, is inside its 30 minute countdown.
fn restart_in(minutes: i64, now: DateTime<Local>) -> Server {
    let at = (now + TimeDelta::minutes(minutes)).format("%H:%M").to_string();
    Server {
        endpoint: "a".into(),
        restart_enabled: true,
        restart_days: schedule::ALL_DAYS,
        auto_times: false,
        manual_times: vec![at],
        ..Server::default()
    }
}

fn scheduled(server: &Server) -> Arc<Engine> {
    Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            restart_countdown: 30,
            no_save: true,
            ..Default::default()
        },
        false,
    )
}

#[test]
fn a_cancelled_restart_stays_cancelled_after_an_edit_or_a_reopened_app() {
    let now = Local::now();
    let server = restart_in(11, now);
    let engine = scheduled(&server);
    engine.live()[0].state = State::Running;
    engine.run_schedules_at(0, &server, now);
    assert_eq!(engine.live()[0].state, State::Stopping, "its countdown began");
    // The admin calls it off.
    engine.live()[0].state = State::Running;
    engine.run_schedules_at(0, &server, now + TimeDelta::seconds(1));
    assert_eq!(engine.live()[0].state, State::Running);
    // Another time is added, which works the next restart out afresh.
    let mut edited = server.clone();
    edited.manual_times.push((now + TimeDelta::hours(5)).format("%H:%M").to_string());
    engine.config().servers[0] = edited.clone();
    engine.run_schedules_at(0, &edited, now + TimeDelta::seconds(2));
    assert_eq!(
        engine.live()[0].state,
        State::Running,
        "the slot called off isn't taken again after an edit"
    );
    // Switched off and on again.
    let off = Server {
        restart_enabled: false,
        ..edited.clone()
    };
    engine.config().servers[0] = off.clone();
    engine.run_schedules_at(0, &off, now + TimeDelta::seconds(3));
    engine.config().servers[0] = edited.clone();
    engine.run_schedules_at(0, &edited, now + TimeDelta::seconds(4));
    assert_eq!(engine.live()[0].state, State::Running, "nor after switching restarts off and on");
    // The app is opened again with the settings as saved.
    let reopened = Engine::new(engine.config().clone(), false);
    reopened.live()[0].state = State::Running;
    reopened.run_schedules_at(0, &edited, now + TimeDelta::seconds(5));
    assert_eq!(reopened.live()[0].state, State::Running, "nor when the app is opened again");
    assert!(
        reopened.live()[0].next_restart.is_some_and(|next| next > now + TimeDelta::hours(4)),
        "the next one is still planned"
    );
}

#[test]
fn a_run_begun_inside_the_countdown_is_not_restarted_again() {
    let now = Local::now();
    let server = restart_in(11, now);
    let engine = scheduled(&server);
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        // Started 5 minutes ago, after the countdown should have begun: this slot's restart, or a fresh start.
        live[0].started = since(Duration::from_secs(5 * 60));
    }
    engine.run_schedules_at(0, &server, now);
    assert_eq!(engine.live()[0].state, State::Running, "it only just started");
    assert!(engine.live()[0].next_restart.is_some_and(|next| next > now + TimeDelta::hours(20)));
    // One up since before the countdown still restarts.
    let Some(before) = since(Duration::from_secs(40 * 60)) else {
        return;
    };
    let engine = scheduled(&server);
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].started = Some(before);
    }
    engine.run_schedules_at(0, &server, now);
    assert_eq!(engine.live()[0].state, State::Stopping);
}

#[cfg(windows)]
#[test]
fn a_force_stop_while_starting_is_no_crash_and_keeps_its_pause() {
    let server = Server {
        name: "Forced".into(),
        endpoint: "forced".into(),
        auto_start: true,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let pause = Instant::now() + Duration::from_secs(7 * 24 * 3600);
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].started = Some(Instant::now());
        live[0].process = Some(ended_process());
        live[0].exit_asked = true;
        live[0].quick_deaths = 2;
        live[0].auto_start_paused_until = Some(pause);
    }
    engine.watch_process(0, &server);
    assert!(!bad_notice(&engine, "Didn't start"), "the operator stopped it");
    let live = engine.live();
    assert_eq!(live[0].quick_deaths, 2, "nor is it a quick death");
    assert_eq!(
        live[0].auto_start_paused_until,
        Some(pause),
        "Keep running stays on hold as the force stop asked"
    );
}

#[cfg(windows)]
#[test]
fn a_close_from_outside_after_a_refused_force_stop_is_told() {
    use crate::engine::{Killed, RunKey};
    for way in 0..3 {
        let server = Server {
            name: "Refused".into(),
            endpoint: "refused".into(),
            ..Server::default()
        };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        // A child of this test stands in for a game started with administrator rights.
        let mut child = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].process = Process::watch_only(child.id());
        }
        match way {
            0 => engine.kill(0),
            1 => assert!(engine.kill_as(0, "refused") == Ok(Killed::Refused)),
            _ => {
                let run = RunKey::capture(0, &server, &engine.live()[0]);
                engine.kill_unreachable(&run);
            }
        }
        let refused = child.try_wait().unwrap().is_none() && engine.live()[0].log.iter().any(|line| line.contains("Windows refused"));
        let _ = child.kill();
        let _ = child.wait();
        assert!(refused, "{:?}", engine.live()[0].log);
        // Closed from its console later on.
        engine.live()[0].exit_asked = true;
        engine.watch_process(0, &server);
        assert!(
            lock(&engine.notices).list().iter().any(|n| n.text == "Stopped"),
            "way {way}: {:?}",
            engine.live()[0].log
        );
    }
}

#[cfg(windows)]
#[test]
fn a_close_from_outside_after_a_countdown_was_cancelled_is_told() {
    let server = Server {
        name: "Closed".into(),
        endpoint: "closed".into(),
        rcon_enabled: false,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            stop_countdown: true,
            skip_countdown_if_empty: false,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].process = Process::open(std::process::id());
    }
    // This test's own process stands in for the game; the countdown is called off long before its end.
    engine.stop(0, 30, "", crate::engine::After::Restart);
    lock(&engine.pending_restarts).push(0);
    assert!(within(Duration::from_secs(15), || engine.live()[0].in_countdown));
    engine.cancel_countdown(0);
    assert!(within(Duration::from_secs(15), || engine.live()[0].state == State::Running));
    assert!(
        within(Duration::from_secs(15), || lock(&engine.pending_restarts).is_empty()),
        "what was planned after it is off"
    );
    assert!(engine.live()[0].stop_after.is_none());
    {
        let mut live = engine.live();
        live[0].process = Some(ended_process());
        live[0].exit_asked = true;
    }
    engine.watch_process(0, &server);
    assert!(
        lock(&engine.notices).list().iter().any(|n| n.text == "Stopped"),
        "someone closed it from its console: {:?}",
        engine.live()[0].log
    );
}

const TRAITS: &str = "-ForceClearItemTraits";

fn armed_server() -> Server {
    Server {
        name: "Island".into(),
        endpoint: "a".into(),
        clear_item_traits: true,
        ..Server::default()
    }
}

/// This test's own process stands in for the game; the app is opened (again) on `config` with it in `state`.
#[cfg(windows)]
fn reopened(config: crate::config::Config, state: State) -> Arc<Engine> {
    let engine = Engine::new(config, false);
    {
        let server = engine.server(0).unwrap();
        let mut live = engine.live();
        live[0].state = state;
        live[0].run_generation = 1;
        live[0].process = Process::open(std::process::id());
        // The run's own line, whatever the switch is now.
        live[0].applied_line = launch::arguments(&Server {
            clear_item_traits: true,
            ..server
        });
    }
    engine.adopt_one_shots(0, &engine.server(0).unwrap());
    engine
}

#[cfg(windows)]
fn passed_by(process: &Process, cleared: bool) -> crate::config::OneShotRun {
    crate::config::OneShotRun {
        pid: process.pid(),
        created: process.created().unwrap(),
        flags: vec![TRAITS.into()],
        cleared,
    }
}

fn with_run(run: Option<crate::config::OneShotRun>) -> crate::config::Config {
    crate::config::Config {
        servers: vec![armed_server()],
        one_shot_runs: run.map(|run| ("a".to_string(), run)).into_iter().collect(),
        no_save: true,
        ..Default::default()
    }
}

#[cfg(windows)]
fn armed_run() -> Arc<Engine> {
    let own = Process::open(std::process::id()).unwrap();
    Engine::new(with_run(Some(passed_by(&own, false))), false)
}

#[cfg(windows)]
fn starting(set: impl FnOnce(&mut crate::engine::Live)) -> Arc<Engine> {
    let engine = armed_run();
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.state = State::Starting;
        entry.started = Some(Instant::now());
        entry.process = Some(ended_process());
        set(entry);
    }
    engine
}

fn armed(engine: &Engine) -> bool {
    engine.server(0).unwrap().clear_item_traits
}

#[cfg(windows)]
fn told(engine: &Engine, text: &str) -> bool {
    lock(&engine.notices)
        .list()
        .iter()
        .any(|n| n.server == "Island" && n.text.contains(text))
}

#[cfg(windows)]
#[test]
fn a_run_that_came_up_while_the_app_was_closed_still_switches_them_off() {
    let own = Process::open(std::process::id()).unwrap();
    for state in [State::Running, State::Stopping] {
        let engine = reopened(with_run(Some(passed_by(&own, false))), state);
        engine.finish_one_shots(0, &armed_server());
        assert!(!armed(&engine), "{state:?}: the next start must not run it again");
        assert!(told(&engine, "Ran on this start"));
        assert!(engine.config().one_shot_runs["a"].cleared, "remembered, so a later tick is kept");
    }
    // Still starting as the app opened: only once it is up.
    let engine = reopened(with_run(Some(passed_by(&own, false))), State::Starting);
    engine.finish_one_shots(0, &armed_server());
    assert!(armed(&engine));
    engine.live()[0].state = State::Running;
    engine.finish_one_shots(0, &armed_server());
    assert!(!armed(&engine));
    // A crash before the run's identity was kept is no reason to run it again.
    let engine = reopened(
        with_run(Some(crate::config::OneShotRun {
            flags: vec![TRAITS.into()],
            ..Default::default()
        })),
        State::Running,
    );
    engine.finish_one_shots(0, &armed_server());
    assert!(!armed(&engine));
}

#[cfg(windows)]
#[test]
fn a_switch_ticked_again_survives_the_app_being_reopened() {
    // Passed, switched off, then ticked again, and the app reopened while the run goes on. Twice.
    let own = Process::open(std::process::id()).unwrap();
    let first = reopened(with_run(Some(passed_by(&own, false))), State::Running);
    first.finish_one_shots(0, &armed_server());
    assert!(!armed(&first));
    first.config().servers[0].clear_item_traits = true;
    let mut settings = first.config().clone();
    for _ in 0..2 {
        let engine = reopened(settings, State::Running);
        engine.finish_one_shots(0, &armed_server());
        assert!(armed(&engine), "still armed for the next start");
        assert!(lock(&engine.notices).list().is_empty(), "nothing is said to have run");
        assert!(!engine.live()[0].applied_line.contains(TRAITS), "only the line lost it");
        settings = engine.config().clone();
    }
}

#[cfg(windows)]
#[test]
fn a_run_this_app_has_no_record_of_switches_them_off_once() {
    let own = Process::open(std::process::id()).unwrap();
    let other = crate::config::OneShotRun {
        created: 1,
        ..passed_by(&own, true)
    };
    for run in [None, Some(other)] {
        let engine = reopened(with_run(run), State::Running);
        engine.finish_one_shots(0, &armed_server());
        assert!(!armed(&engine), "its line carries it, so the next start must not");
        assert!(told(&engine, "switched off"));
        // Ticked again since, which is now known to be for the next start.
        engine.config().servers[0].clear_item_traits = true;
        let again = reopened(engine.config().clone(), State::Running);
        again.finish_one_shots(0, &armed_server());
        assert!(armed(&again));
    }
    // A line only guessed from the settings: it may have run, and is said to be no more than that.
    let engine = reopened(with_run(None), State::Running);
    {
        let mut live = engine.live();
        live[0].started = Some(Instant::now());
        live[0].guessed_line_run = live[0].started;
    }
    engine.finish_one_shots(0, &armed_server());
    assert!(!armed(&engine) && told(&engine, "May have run"));
}

#[cfg(windows)]
#[test]
fn a_start_whose_server_was_down_again_as_the_app_opened_switches_them_off() {
    let own = Process::open(std::process::id()).unwrap();
    for (cleared, left) in [(false, false), (true, true)] {
        let engine = Engine::new(with_run(Some(passed_by(&own, cleared))), false);
        engine.adopt_running();
        assert_eq!(
            armed(&engine),
            left,
            "one never seen to end may have run; one already switched off was ticked since"
        );
        assert_eq!(told(&engine, "May have run"), !left);
    }
}

#[cfg(windows)]
#[test]
fn a_start_that_goes_down_before_it_is_up_keeps_them() {
    let engine = starting(|entry| entry.game_seen = true);
    engine.watch_process(0, &armed_server());
    assert!(
        armed(&engine) && engine.config().one_shot_runs.is_empty(),
        "nothing has run yet, and reopening the app mustn't think so"
    );
}

#[cfg(windows)]
#[test]
fn a_run_that_never_came_up_keeps_them_only_when_it_certainly_never_used_them() {
    let Some(long) = since(Duration::from_secs(10 * 60)) else { return };
    let ended = |state: State, started: Instant, ready: u64| {
        let engine = starting(|entry| {
            entry.state = state;
            entry.run_generation = 1;
            entry.started = Some(started);
            entry.game_seen = true;
            entry.event_counts[Event::Ready.slot()] = ready;
        });
        engine.watch_process(0, &armed_server());
        engine
    };
    // Stopped by hand straight after it was started.
    let engine = ended(State::Stopping, Instant::now(), 0);
    assert!(
        armed(&engine) && engine.config().one_shot_runs.is_empty(),
        "it can't have loaded the world yet"
    );
    // Never said to be up, but long enough to have wiped; or up and down again between two looks.
    for (state, started, ready) in [
        (State::Starting, long, 0),
        (State::Stopping, long, 0),
        (State::Running, Instant::now(), 1),
        (State::Stopping, Instant::now(), 1),
    ] {
        let engine = ended(state, started, ready);
        assert!(!armed(&engine), "{state:?}: the next start must not run it again");
        assert!(told(&engine, "May have run") && engine.config().one_shot_runs.is_empty());
    }
}

#[cfg(windows)]
#[test]
fn a_start_over_one_whose_end_was_never_judged_does_not_pass_them_again() {
    let engine = armed_run();
    engine.config().servers[0].wipe_tinker_exploit = true;
    let server = engine.server(0).unwrap();
    // Only what that start passed is taken off; saving is off here, so the other waits too.
    let held = engine.pass_one_shots(0, &server).expect("a start without it");
    assert!(!launch::arguments(&held).contains(TRAITS));
    assert!(!armed(&engine) && engine.server(0).unwrap().wipe_tinker_exploit);
    assert!(told(&engine, "May have run"));
}

#[test]
fn an_edit_keeps_a_restart_waiting_for_its_turn_or_says_why_not() {
    let now = Local::now();
    let engine = two_servers(true);
    let server = Server {
        name: "one".into(),
        folder: engine.server(0).unwrap().folder,
        ..restart_in(11, now)
    };
    engine.config().servers[0] = server.clone();
    engine.config().restart_countdown = 30;
    engine.live()[0].state = State::Running;
    assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    engine.run_schedules_at(0, &server, now);
    assert!(engine.live()[0].restart_blocked, "it waits for the other server");
    // Another time is added: tonight's is still in the schedule.
    let mut edited = server.clone();
    edited.manual_times.push((now + TimeDelta::hours(5)).format("%H:%M").to_string());
    engine.config().servers[0] = edited.clone();
    engine.run_schedules_at(0, &edited, now + TimeDelta::seconds(1));
    assert!(engine.live()[0].restart_wanted.is_some(), "so it keeps waiting");
    // Then its own time is taken out.
    edited.manual_times.remove(0);
    engine.config().servers[0] = edited.clone();
    engine.run_schedules_at(0, &edited, now + TimeDelta::seconds(2));
    let live = engine.live();
    assert!(live[0].restart_wanted.is_none());
    assert!(
        live[0]
            .log
            .iter()
            .any(|line| line.contains("was dropped") && line.contains(&server.manual_times[0])),
        "and the console says which and why"
    );
}

#[cfg(windows)]
#[test]
fn a_loader_that_ends_before_its_game_is_found_never_leaves_them_armed() {
    let engine = starting(|entry| {
        entry.run_generation = 1;
        entry.on_loader = true;
    });
    engine.watch_process(0, &armed_server());
    assert!(!armed(&engine), "the game it started may run on with the flag, unseen");
    assert!(told(&engine, "May have run"));
}

#[cfg(windows)]
#[test]
fn a_loader_force_stopped_before_its_game_is_found_never_leaves_them_armed() {
    let engine = starting(|entry| {
        entry.run_generation = 1;
        entry.on_loader = true;
    });
    engine.kill(0);
    assert!(!engine.live()[0].on_loader, "the kill lets the loader go");
    engine.watch_process(0, &armed_server());
    assert!(!armed(&engine), "the game it started may run on with the flag, unseen");
}

#[cfg(windows)]
#[test]
fn a_start_that_got_as_far_as_a_process_is_not_forgotten_as_one_that_never_ran() {
    let engine = armed_run();
    engine.forget_one_shots("a", false);
    assert!(!engine.config().one_shot_runs.is_empty());
}

#[test]
fn a_restart_comes_nearer_again_once_a_wrong_clock_is_put_right() {
    let now = Local::now();
    let server = restart_in(120, now);
    let engine = scheduled(&server);
    engine.live()[0].state = State::Running;
    let tonight = next_restart(&server, now, 0);
    // Planned while the clock was a month ahead.
    engine.run_schedules_at(0, &server, now + TimeDelta::days(30));
    assert!(engine.live()[0].next_restart > tonight);
    engine.run_schedules_at(0, &server, now);
    assert_eq!(engine.live()[0].next_restart, tonight);
    // The clock jumps past it: said once, and not made late.
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(180));
    assert_eq!(engine.live()[0].state, State::Running);
    assert_eq!(engine.live()[0].restart_handled, None, "a missed one wasn't made");
    // Put right again, it is still tonight's.
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(1));
    assert_eq!(engine.live()[0].next_restart, tonight);
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(91));
    assert_eq!(engine.live()[0].state, State::Stopping, "its countdown begins on time");
    // Called off, then the clock goes back a little: not a second time.
    engine.live()[0].state = State::Running;
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(80));
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(92));
    assert_eq!(engine.live()[0].state, State::Running);
}

#[test]
fn a_clock_put_right_never_cuts_a_restarts_warning_short() {
    let at = |day, hour, minute, second| Local.with_ymd_and_hms(2026, 11, day, hour, minute, second).unwrap();
    let server = Server {
        manual_times: vec!["04:00".into()],
        ..restart_in(0, at(4, 1, 0, 0))
    };
    let skipped = "The restart set for 04:00 was skipped, as this PC's clock was put right too late";
    for (minute, second) in [(30, 20), (35, 0), (59, 40)] {
        let engine = scheduled(&server);
        engine.live()[0].state = State::Running;
        // Planned while the clock was a month ahead.
        engine.run_schedules_at(0, &server, at(4, 1, 0, 0) + TimeDelta::days(30));
        for later in 0..2 {
            engine.run_schedules_at(0, &server, at(4, 3, minute, second + later));
        }
        assert_eq!(engine.live()[0].state, State::Running, "put right at 03:{minute}:{second}");
        assert_eq!(said(&engine, skipped), 1, "{:?}", engine.live()[0].log);
        assert_eq!(engine.live()[0].next_restart, Some(at(5, 4, 0, 0)));
        engine.run_schedules_at(0, &server, at(5, 3, 30, 0));
        assert_eq!(engine.live()[0].state, State::Stopping, "the next night's is made");
    }
    let engine = scheduled(&server);
    engine.live()[0].state = State::Running;
    engine.run_schedules_at(0, &server, at(4, 1, 0, 0) + TimeDelta::days(30));
    engine.run_schedules_at(0, &server, at(4, 3, 29, 0));
    engine.run_schedules_at(0, &server, at(4, 3, 30, 0));
    assert_eq!(engine.live()[0].state, State::Stopping, "in time for its whole countdown");
    assert_eq!(said(&engine, skipped), 0);
}

#[test]
fn a_restart_that_waited_through_a_clock_put_back_counts_down_no_longer_than_set() {
    let now = Local::now();
    let server = restart_in(180, now);
    let engine = scheduled(&server);
    let wanted = {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].restart_wanted = Some(Instant::now());
        live[0].restart_blocked = true;
        live[0].scheduled_restart_due = Some(now + TimeDelta::minutes(180));
        WantedRestart::of(&live[0]).unwrap()
    };
    engine.begin_wanted_restart(0, &server, now, 30, wanted);
    assert!(within(Duration::from_secs(10), || engine.live()[0].countdown.is_some()));
    let left = engine.live()[0].countdown;
    assert!(left.is_some_and(|left| left <= 30 * 60), "{left:?}");
    engine.live()[0].cancel.store(true, Ordering::Release);
}

#[test]
fn messages_follow_a_clock_put_back_and_never_repeat_for_a_small_step() {
    use chrono::NaiveDateTime;
    let at = |text: &str| {
        let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
        naive.and_local_timezone(Local).unwrap()
    };
    let message = |fixed_time: bool| crate::config::Message {
        text: "Hello".into(),
        minutes: 60,
        days: schedule::ALL_DAYS,
        time: "12:00".into(),
        fixed_time,
        ..Default::default()
    };
    let server = Server {
        endpoint: "a".into(),
        messages: vec![message(true), message(false)],
        ..Default::default()
    };
    let engine = scheduled(&server);
    engine.live()[0].state = State::Running;
    let next = |now: &str| {
        engine.send_messages(0, &server, at(now));
        engine.live()[0].next_messages.iter().map(|at| at.unwrap()).collect::<Vec<_>>()
    };
    next("2026-07-20 11:00:00");
    assert_eq!(
        next("2026-07-15 11:00:00"),
        [at("2026-07-15 12:00:00"), at("2026-07-15 12:00:00")],
        "a clock put back days"
    );
    let after = next("2026-07-15 12:00:00");
    assert_eq!(after, [at("2026-07-16 12:00:00"), at("2026-07-15 13:00:00")]);
    // A step back of seconds just after they went out.
    assert_eq!(next("2026-07-15 11:59:58"), [at("2026-07-16 12:00:00"), at("2026-07-15 12:59:00")]);
    assert_eq!(next("2026-07-15 12:00:01")[0], at("2026-07-16 12:00:00"));
}

#[test]
fn a_handled_time_from_a_wrong_clock_never_hides_a_saved_one() {
    let now = Local::now();
    let server = restart_in(11, now);
    let engine = scheduled(&server);
    let due = next_restart(&server, now, 0).unwrap();
    engine.config().restarts_handled.insert("a".into(), due.timestamp());
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].restart_handled = Some(now + TimeDelta::days(400));
    }
    engine.run_schedules_at(0, &server, now);
    assert_eq!(engine.live()[0].state, State::Running, "the one called off stays so");
}

/// Two restarts whose countdowns begin now and 4 minutes from now, with a schedule left after either is edited.
fn two_slots(now: DateTime<Local>) -> Server {
    let mut server = restart_in(29, now);
    server
        .manual_times
        .extend([34, 300].map(|minutes| (now + TimeDelta::minutes(minutes)).format("%H:%M").to_string()));
    server
}

#[test]
fn a_restart_called_off_stays_so_when_a_later_one_came_up_meanwhile() {
    let now = Local::now();
    let server = two_slots(now);
    let engine = scheduled(&server);
    engine.live()[0].state = State::Running;
    engine.run_schedules_at(0, &server, now);
    assert_eq!(engine.live()[0].state, State::Stopping, "the first one's countdown began");
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(5));
    // The admin calls it off, and the schedule is edited.
    engine.live()[0].state = State::Running;
    let mut edited = server.clone();
    edited.manual_times.pop();
    engine.config().servers[0] = edited.clone();
    engine.run_schedules_at(0, &edited, now + TimeDelta::minutes(6));
    assert_eq!(engine.live()[0].state, State::Running, "neither fires after all");
}

#[test]
fn taking_out_a_waiting_restart_keeps_the_later_one_it_stood_for() {
    let now = Local::now();
    let engine = two_servers(true);
    let server = Server {
        name: "one".into(),
        folder: engine.server(0).unwrap().folder,
        ..two_slots(now)
    };
    engine.config().servers[0] = server.clone();
    engine.config().restart_countdown = 30;
    engine.live()[0].state = State::Running;
    assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    engine.run_schedules_at(0, &server, now);
    engine.run_schedules_at(0, &server, now + TimeDelta::minutes(5));
    let first = engine.live()[0]
        .scheduled_restart_due
        .expect("the first waits for its turn, and the second with it");
    let mut edited = server.clone();
    edited.manual_times.remove(0);
    engine.config().servers[0] = edited.clone();
    engine.run_schedules_at(0, &edited, now + TimeDelta::minutes(6));
    let live = engine.live();
    assert!(live[0].restart_wanted.is_some(), "the second is still due");
    assert_eq!(
        live[0].scheduled_restart_due,
        Some(first + TimeDelta::minutes(5)),
        "at its own time"
    );
}

#[test]
fn a_slot_passed_over_for_a_fresh_start_is_said() {
    let now = Local::now();
    let later = restart_in(300, now);
    let engine = scheduled(&later);
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].started = since(Duration::from_secs(5 * 60));
    }
    engine.run_schedules_at(0, &later, now);
    assert!(
        !engine.live()[0].log.iter().any(|line| line.contains("was skipped")),
        "nothing was passed over"
    );
    // A time 11 minutes away is added, inside its 30 minute countdown, to a server started 5 minutes ago.
    let added = restart_in(11, now);
    engine.config().servers[0] = added.clone();
    engine.run_schedules_at(0, &added, now);
    let live = engine.live();
    assert_eq!(live[0].state, State::Running);
    assert!(live[0]
        .log
        .iter()
        .any(|line| line.contains("was skipped") && line.contains(&added.manual_times[0])));
}

#[test]
fn what_a_start_passes_is_on_disk_before_it_begins() {
    let root = TestDir::new("hub-one-shot");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("config.json");
    let engine = Engine::new(
        crate::config::Config {
            no_save: false,
            ..with_run(None)
        },
        false,
    );
    engine.use_test_settings_target(&file);
    assert!(engine.pass_one_shots(0, &armed_server()).is_none(), "passed as it is");
    assert!(
        std::fs::read_to_string(&file).is_ok_and(|text| text.contains("one_shot_runs") && text.contains(TRAITS)),
        "kept before the launch"
    );
    assert!(armed(&engine), "until the start is up");
    // It can't be kept: not passed at all, rather than run again after a crash, and still armed.
    engine.config().one_shot_runs.clear();
    engine.fail_saves.store(true, std::sync::atomic::Ordering::SeqCst);
    let held = engine.pass_one_shots(0, &armed_server()).expect("a start without it");
    assert!(!launch::arguments(&held).contains(TRAITS));
    assert!(armed(&engine) && engine.config().one_shot_runs.is_empty());
    assert!(bad_notice(&engine, "one-time wipe"), "and it is said");
}

#[test]
fn a_player_named_like_the_server_is_still_a_player() {
    let root = TestDir::new("hub-server-name");
    let server = Server {
        endpoint: "a".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    std::fs::write(
        server.log_file(),
        "2026.11.04_10.15.00: SERVER: Admin (Bob): free dinos\n2026.11.04_10.15.01: SERVER: back soon (maybe): sorry\n",
    )
    .unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].players = vec![logwatch::Player {
            name: "SERVER: Admin".into(),
            id: "0002".into(),
            profile: String::new(),
        }];
    }
    engine.tail_log(0, &server);
    {
        let live = engine.live();
        let said: Vec<&String> = live[0].chat.iter().collect();
        assert!(
            said[0].ends_with("Bob (SERVER: Admin): free dinos"),
            "the player online said it: {said:?}"
        );
        assert!(
            said[1].ends_with("SERVER: back soon (maybe): sorry"),
            "nobody has that name, so it is an announcement: {said:?}"
        );
        assert_eq!(live[0].players[0].profile, "Bob", "and their in-game name is learnt");
    }
}

/// A local webhook receiver that keeps the words of each alert posted to it in the order they came.
fn sink() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let link = format!("http://{}/webhook", listener.local_addr().unwrap());
    let posted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let list = posted.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (mut request, mut piece) = (Vec::new(), [0u8; 4096]);
            let body = loop {
                let Ok(n @ 1..) = stream.read(&mut piece) else { break None };
                request.extend_from_slice(&piece[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head.lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|n| n.trim().parse::<usize>().ok())
                });
                if length.is_some_and(|length| body.len() >= length) {
                    break serde_json::from_str::<serde_json::Value>(body).ok();
                }
            };
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let text = body
                .as_ref()
                .and_then(|body| body["text"].as_str().or_else(|| body["embeds"][0]["description"].as_str()));
            if let Some(text) = text {
                let text = text.trim_start_matches("**Island**: ");
                let mut plain = String::with_capacity(text.len());
                let mut chars = text.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\\' && chars.peek().is_some_and(|next| "\\*_~`|>[]()#".contains(*next)) {
                        plain.push(chars.next().unwrap());
                    } else {
                        plain.push(c);
                    }
                }
                lock(&list).push(plain);
            }
        }
    });
    (link, posted)
}

/// A server named Island whose log is read, with every alert on and posted to `sink`.
fn read_server(
    name: &str,
    state: State,
    set: impl FnOnce(&mut Server),
) -> (PathBuf, Server, Arc<Engine>, Arc<std::sync::Mutex<Vec<String>>>) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", crate::config::new_id()));
    let (webhook_url, posted) = sink();
    let mut server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: root.to_string_lossy().into_owned(),
        webhook_url,
        ..Server::default()
    };
    server.alerts.iter_mut().for_each(|rule| rule.enabled = true);
    set(&mut server);
    std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = state;
        live[0].started = Some(Instant::now());
        live[0].applied_line = launch::arguments(&server);
        live[0].recovery_run = crate::engine::RunFiles::capture(&server, &live[0].applied_line);
    }
    (root, server, engine, posted)
}

fn logged(server: &Server, text: &str) {
    use std::io::Write;
    File::options()
        .create(true)
        .append(true)
        .open(server.log_file())
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn has(posted: &std::sync::Mutex<Vec<String>>, words: &str) -> bool {
    lock(posted).iter().any(|text| text.contains(words))
}

#[test]
fn a_log_read_takes_each_event_in_its_order() {
    let (root, server, engine, posted) = read_server("sup24-events", State::Running, |server| server.admin_tags = " [Raid] ,,".into());
    engine.live()[0].players = vec![logwatch::Player {
        name: "Ann".into(),
        id: "0003".into(),
        profile: String::new(),
    }];
    let lines = [
        "2026.11.04_10.15.00: Rex [UniqueNetId:0002 Platform:None] joined this ARK!",
        "2026.11.04_10.15.01: Rex [UniqueNetId:0002 Platform:None] joined this ARK!",
        "2026.11.04_10.15.02: Rex (Bob): hello",
        "2026.11.04_10.15.03: AdminCmd: kick [raid]",
        "2026.11.04_10.15.04: Rex (Bob): [RAID] base",
        "2026.11.04_10.15.05: Ann [UniqueNetId:0003 Platform:None] left this ARK!",
        "2026.11.04_10.15.06: nothing to see",
        "2026.11.04_10.15.07: Closing by request",
    ];
    logged(&server, &format!("{}\n", lines.join("\n")));
    engine.tail_log(0, &server);
    {
        let live = engine.live();
        let entry = &live[0];
        assert_eq!((entry.state, entry.exit_asked), (State::Stopping, true));
        assert_eq!(entry.event_counts, [0, 0, 1, 2, 1, 1, 2]);
        assert_eq!(
            entry.players,
            [logwatch::Player {
                name: "Rex".into(),
                id: "0002".into(),
                profile: "Bob".into()
            }]
        );
        let console: Vec<&str> = entry
            .log
            .iter()
            .map(|line| line.split_once("] ").map_or(line.as_str(), |(_, text)| text))
            .collect();
        assert_eq!(console, lines);
        assert_eq!(entry.chat.len(), 2);
        assert_eq!(entry.log_pos, std::fs::metadata(server.log_file()).unwrap().len());
        assert_eq!(entry.log_path, server.log_file());
    }
    let wanted = [
        "🟢 **Island** · Rex joined",
        "🟢 **Island** · Rex joined",
        "Rex: hello",
        "kick [raid]",
        "2026.11.04_10.15.04: Rex (Bob): [RAID] base",
        "Rex: [RAID] base",
        "🔴 **Island** · Ann left",
    ];
    assert!(
        within(Duration::from_secs(20), || lock(&posted).len() >= wanted.len()),
        "{:?}",
        lock(&posted)
    );
    assert_eq!(*lock(&posted), wanted);
    let history: Vec<(String, String, u32)> = engine
        .server(0)
        .unwrap()
        .history
        .iter()
        .map(|h| (h.id.clone(), h.profile.clone(), h.sessions))
        .collect();
    assert_eq!(history, [("0003".into(), String::new(), 1), ("0002".into(), "Bob".into(), 2)]);
    assert!(lock(&engine.players_unsaved).is_some());
    // Nothing new: nothing is taken twice.
    *lock(&engine.players_unsaved) = None;
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].event_counts, [0, 0, 1, 2, 1, 1, 2]);
    assert!(lock(&engine.players_unsaved).is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn only_a_profile_learnt_anew_is_kept_without_a_join() {
    let (root, server, engine, _) = read_server("sup24-profile", State::Running, |_| {});
    engine.config().servers[0].remember_player("Rex", "0002", true);
    engine.live()[0].players = vec![logwatch::Player {
        name: "Rex".into(),
        id: "0002".into(),
        profile: String::new(),
    }];
    for learnt in [true, false] {
        logged(&server, "2026.11.04_10.15.02: Rex (Bob): hello\n");
        engine.tail_log(0, &server);
        assert_eq!(engine.server(0).unwrap().history[0].profile, "Bob");
        assert_eq!(lock(&engine.players_unsaved).take().is_some(), learnt, "learnt {learnt}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_log_is_read_only_while_its_run_goes_on_and_once_it_is_the_runs_own() {
    let (root, server, engine, posted) = read_server("sup24-ready", State::Starting, |_| {});
    logged(&server, "Log file open, 11/04/26 10:15:00\nClosing by request\n");
    for (state, launching) in [
        (State::Stopped, false),
        (State::Busy, false),
        (State::Starting, true),
        (State::Running, true),
    ] {
        {
            let mut live = engine.live();
            (live[0].state, live[0].launching) = (state, launching);
        }
        engine.tail_log(0, &server);
        let live = engine.live();
        assert_eq!(
            (live[0].log_pos, live[0].log_path.clone()),
            (0, PathBuf::new()),
            "{state:?} {launching}"
        );
    }
    {
        let mut live = engine.live();
        (live[0].state, live[0].launching) = (State::Starting, false);
        live[0].awaited_log = Some("Log file open, 11/04/26 10:15:00".into());
    }
    // Still the last run's log.
    engine.tail_log(0, &server);
    assert!(!engine.live()[0].log_wait_warned && engine.live()[0].log.is_empty());
    if let Some(long) = since(NEW_LOG_WAIT + Duration::from_secs(1)) {
        engine.live()[0].started = Some(long);
        for _ in 0..2 {
            engine.tail_log(0, &server);
        }
        assert!(engine.live()[0].log_wait_warned);
        assert_eq!(
            engine.live()[0].log.iter().filter(|line| line.contains(NO_NEW_LOG)).count(),
            1,
            "said once"
        );
    }
    assert!(engine.live()[0].awaited_log.is_some() && engine.live()[0].log_path == PathBuf::new());
    // Its own log: asked to close while it starts, it goes on starting until its end is seen.
    std::fs::write(server.log_file(), "Log file open, 11/04/26 11:15:00\nClosing by request\n").unwrap();
    engine.tail_log(0, &server);
    {
        let live = engine.live();
        assert!(live[0].awaited_log.is_none() && live[0].exit_asked);
        assert_eq!((live[0].state, live[0].log_path.clone()), (State::Starting, server.log_file()));
    }
    logged(&server, "Server has completed startup and is now advertising for join.\n");
    engine.tail_log(0, &server);
    assert_eq!(engine.state_of(0), Some(State::Running));
    assert!(
        within(Duration::from_secs(20), || has(&posted, "Ready for players")),
        "{:?}",
        lock(&posted)
    );
    // Said again, it changes nothing.
    engine.live()[0].state = State::Stopping;
    logged(&server, "Server has completed startup and is now advertising for join.\n");
    engine.tail_log(0, &server);
    assert_eq!(engine.state_of(0), Some(State::Stopping));
    assert_eq!(lock(&posted).iter().filter(|text| text.contains("Ready for players")).count(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_countdown_repeated_into_chat_is_not_posted_as_chat() {
    let countdown = |server: &mut Server| {
        let index = crate::webhooks::ALERTS
            .iter()
            .position(|(kind, _)| *kind == Alert::Countdown)
            .unwrap();
        server.alerts[index].enabled = false;
    };
    let (root, server, engine, posted) = read_server("sup24-echo", State::Stopping, countdown);
    logged(
        &server,
        "2026.11.04_10.15.00: SERVER: 10...\n2026.11.04_10.15.01: SERVER: Shutdown cancelled!\n2026.11.04_10.15.02: SERVER: 10 left...\n",
    );
    engine.tail_log(0, &server);
    assert!(within(Duration::from_secs(20), || has(&posted, "10 left...")));
    // Counting down no more, so a number is someone's own.
    engine.live()[0].state = State::Running;
    logged(&server, "2026.11.04_10.15.03: SERVER: 9...\n");
    engine.tail_log(0, &server);
    assert!(within(Duration::from_secs(20), || has(&posted, "9...")));
    assert_eq!(*lock(&posted), ["SERVER: 10 left...", "SERVER: 9..."]);
    assert_eq!(engine.live()[0].chat.len(), 4, "the chat page has them all");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_read_that_lands_after_its_run_moved_on_is_left_for_the_next_tick() {
    type Move = fn(&mut crate::engine::Live);
    let moved: [(&str, Move); 6] = [
        ("launching", |entry| entry.launching = true),
        ("awaited", |entry| entry.awaited_log = Some("other".into())),
        ("path", |entry| entry.log_path = PathBuf::from("other.log")),
        ("position", |entry| entry.log_pos = 1),
        ("started", |entry| entry.started = Some(Instant::now())),
        ("not at all", |_| {}),
    ];
    for (what, change) in moved {
        let (root, server, engine, _) = read_server("sup24-moved", State::Starting, |_| {});
        logged(&server, "Server has completed startup and is now advertising for join.\n");
        let reader = {
            let (engine, server) = (engine.clone(), server.clone());
            std::thread::spawn(move || {
                SLOW_READ.set(Duration::from_secs(4));
                engine.tail_log(0, &server);
            })
        };
        std::thread::sleep(Duration::from_millis(500));
        change(&mut engine.live()[0]);
        reader.join().unwrap();
        assert_eq!(
            engine.state_of(0),
            Some(if what == "not at all" { State::Running } else { State::Starting }),
            "{what}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn bounded_log_reads_resume_at_record_boundaries_after_tiny_and_oversized_lines() {
    let dir = crate::paths::own_dir("log-record-limit");
    let log = dir.join("game.log");
    std::fs::write(&log, format!("{}last\npartial", "a\n".repeat(MAX_LOG_RECORDS))).unwrap();
    let (pos, batch, mark) = read_new_lines(&log, 0, None).unwrap();
    assert_eq!(batch.lines().count(), MAX_LOG_RECORDS);
    let (pos, line, mark) = read_new_lines(&log, pos, Some(&mark)).unwrap();
    assert_eq!(line, "last");
    assert!(read_new_lines(&log, pos, Some(&mark)).is_none());

    std::fs::write(&log, format!("{}fragment\nnext\n", "X".repeat(MAX_LOG_READ as usize))).unwrap();
    let (pos, skipped, mark) = read_new_lines(&log, 0, None).unwrap();
    assert_eq!(pos, MAX_LOG_READ);
    assert!(skipped.contains("omitted"));
    let (_, line, _) = read_new_lines(&log, pos, Some(&mark)).unwrap();
    assert_eq!(line, "next");
}

#[test]
fn rotation_and_partial_regrowth_keep_new_prefixes() {
    let dir = crate::paths::own_dir("log-rotation");
    let log = dir.join("game.log");
    std::fs::write(&log, b"first\n").unwrap();
    let (pos, _, mark) = read_new_lines(&log, 0, None).unwrap();
    assert!(read_new_lines(&log, pos, Some(&mark)).is_none());
    std::fs::rename(&log, dir.join("old")).unwrap();
    std::fs::write(&log, b"ready\n").unwrap();
    let (pos, line, mark) = read_new_lines(&log, pos, Some(&mark)).unwrap();
    assert_eq!(line, "ready");
    std::fs::write(&log, b"jo").unwrap();
    let (pos, _, mark) = read_new_lines(&log, pos, Some(&mark)).unwrap();
    assert_eq!(pos, 0);
    std::fs::write(&log, b"joined now\n").unwrap();
    let (pos, line, mark) = read_new_lines(&log, pos, Some(&mark)).unwrap();
    assert_eq!(line, "joined now");
    std::fs::write(&log, b"ready again today\n").unwrap();
    assert_eq!(read_new_lines(&log, pos, Some(&mark)).unwrap().1, "ready again today");
}

#[test]
fn a_log_that_cannot_be_read_is_followed_from_where_it_was_left() {
    let (root, server, engine, _) = read_server("sup24-unread", State::Running, |_| {});
    let old = server.log_file().with_file_name("old.log");
    {
        let mut live = engine.live();
        (live[0].log_path, live[0].log_pos) = (old.clone(), 70);
        live[0].log_seen.insert(server.log_file(), 40);
    }
    // Its log isn't there yet.
    engine.tail_log(0, &server);
    {
        let live = engine.live();
        assert_eq!(
            (live[0].log_path.clone(), live[0].log_pos, live[0].log_seen.get(&old).copied()),
            (server.log_file(), 40, Some(70))
        );
    }
    engine.live()[0].log_pos = 41;
    engine.tail_log(0, &server);
    assert_eq!(engine.live()[0].log_pos, 41, "the same log, so where it got to stays");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_join_backs_the_player_up_only_when_asked_to() {
    for wanted in [true, false] {
        let (root, server, engine, _) = read_server("sup24-player", State::Running, |server| {
            server.player_backup = wanted;
            server.name = format!("sup24-player-{wanted}-{}", crate::config::new_id());
        });
        logged(
            &server,
            "2026.11.04_10.15.00: Rex [UniqueNetId:0002 Platform:None] joined this ARK!\n",
        );
        engine.tail_log(0, &server);
        let queued = lock(&super::PLAYER_JOBS)
            .iter()
            .filter(|job| job.server == server.name && job.id == "0002" && job.joined)
            .count();
        assert_eq!(queued, usize::from(wanted));
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// `two_servers` with ids, the first one running with `set`, and the second holding the restart turn if `held`.
fn waiting_restart(held: bool, set: impl FnOnce(&mut Server)) -> (Arc<Engine>, Server) {
    let engine = two_servers(true);
    {
        let mut config = engine.config();
        for server in &mut config.servers {
            server.endpoint = server.name.clone();
        }
        set(&mut config.servers[0]);
    }
    engine.live()[0].state = State::Running;
    if held {
        assert!(engine.take_restart_turn(&engine.server(1).unwrap()));
    }
    let server = engine.server(0).unwrap();
    (engine, server)
}

#[test]
fn a_timed_restart_that_waited_too_long_or_whose_server_went_down_starts_its_interval_over() {
    for up in [true, false] {
        let (engine, server) = waiting_restart(true, |server| server.restart_every_hours = 2);
        let Some(long_ago) = since(RESTART_WAIT + Duration::from_secs(1)) else {
            return;
        };
        {
            let mut live = engine.live();
            let entry = &mut live[0];
            entry.state = if up { State::Running } else { State::Stopped };
            entry.restart_wanted = Some(if up { long_ago } else { Instant::now() });
            (
                entry.restart_timed,
                entry.restart_memory,
                entry.restart_blocked,
                entry.respawn_next_start,
            ) = (true, true, true, true);
            entry.scheduled_restart_due = Some(Local::now());
            entry.timed_since = Some(Instant::now());
            entry.timed_due = Some((Instant::now() + Duration::from_secs(3600), 2));
        }
        engine.run_schedules(0, &server);
        let live = engine.live();
        let entry = &live[0];
        assert!(
            entry.restart_wanted.is_none()
                && entry.scheduled_restart_due.is_none()
                && entry.timed_since.is_none()
                && entry.timed_due.is_none()
        );
        assert_eq!(
            (
                entry.restart_timed,
                entry.restart_memory,
                entry.restart_blocked,
                entry.respawn_next_start
            ),
            (false, false, false, false)
        );
        drop(live);
        assert_eq!(bad_notice(&engine, RESTART_GAVE_UP), up, "only one that gave up is a failure");
        assert_eq!(
            lock(&engine.restart_hold).as_ref().map(|(owner, ..)| owner.clone()),
            Some("two".to_string()),
            "the other's turn stays"
        );
    }
}

#[test]
fn a_restart_waits_for_its_turn_and_says_so_once() {
    let (engine, server) = waiting_restart(true, |server| server.memory_restart_gb = 1);
    {
        let mut live = engine.live();
        (live[0].restart_wanted, live[0].restart_memory) = (Some(Instant::now()), true);
    }
    for _ in 0..2 {
        engine.run_schedules(0, &server);
    }
    assert_eq!(said(&engine, "Waiting for another server's restart"), 1);
    assert!(engine.live()[0].restart_blocked && engine.live()[0].restart_wanted.is_some());
    assert_eq!(engine.state_of(0), Some(State::Running));
}

#[test]
fn each_restart_stops_the_server_for_its_own_reason() {
    use crate::engine::After;
    let now = Local::now();
    let due = now + TimeDelta::minutes(5);
    for (kind, after, text) in [
        ("timed", After::Timed, "Restarting at the end of the uptime interval"),
        ("memory", After::Memory, "Restarting because memory usage stayed above the limit"),
        ("scheduled", After::Scheduled, "Restarting for scheduled maintenance"),
    ] {
        let (engine, server) = waiting_restart(false, |server| {
            (server.restart_every_hours, server.memory_restart_gb) = (2, 1);
            *server = Server {
                restart_enabled: kind == "scheduled",
                ..server.clone()
            };
        });
        {
            let mut live = engine.live();
            let entry = &mut live[0];
            entry.restart_wanted = Some(Instant::now());
            (entry.restart_timed, entry.restart_memory, entry.respawn_next_start) = (kind == "timed", kind == "memory", true);
            entry.restart_basis = Some(super::restart_basis(&server));
            entry.next_restart = Some(now + TimeDelta::hours(20));
            entry.scheduled_restart_due = (kind == "scheduled").then_some(due);
            entry.timed_since = Some(Instant::now());
            entry.timed_due = Some((Instant::now() + Duration::from_secs(7200), 2));
        }
        engine.run_schedules_at(0, &server, now);
        let live = engine.live();
        let entry = &live[0];
        assert!(entry.state == State::Stopping && entry.stop_after == Some(after), "{kind}");
        assert!(
            entry.restart_wanted.is_none()
                && entry.scheduled_restart_due.is_none()
                && !entry.restart_timed
                && !entry.restart_memory
                && !entry.restart_blocked
        );
        assert_eq!(
            entry.timed_since.is_none() && entry.timed_due.is_none(),
            kind == "timed",
            "{kind}: only its own interval starts over"
        );
        assert!(entry.respawn_next_start, "{kind}: kept for the start that follows");
        entry.cancel.store(true, Ordering::Relaxed);
        drop(live);
        assert_eq!(said(&engine, text), 1, "{kind}: {:?}", engine.live()[0].log);
        assert_eq!(said(&engine, "Restarting after running 2 hour(s)"), usize::from(kind == "timed"));
    }
}

#[test]
fn a_restart_whose_schedule_went_as_the_turn_came_gives_the_turn_back() {
    let edits: [fn(&mut Server); 2] = [
        |server| server.restart_enabled = false,
        |server| server.restart_time = "01:23".into(),
    ];
    for edit in edits {
        let now = Local::now();
        let (engine, server) = waiting_restart(false, |server| server.restart_enabled = true);
        {
            let mut live = engine.live();
            live[0].restart_wanted = Some(Instant::now());
            live[0].restart_basis = Some(super::restart_basis(&server));
            live[0].next_restart = Some(now + TimeDelta::hours(20));
        }
        // Edited after this look took its copy.
        edit(&mut engine.config().servers[0]);
        engine.run_schedules_at(0, &server, now);
        assert_eq!(engine.state_of(0), Some(State::Running));
        assert!(engine.live()[0].restart_wanted.is_some(), "the next look decides");
        assert!(lock(&engine.restart_hold).is_none(), "so the next server needn't wait for it");
    }
}

#[test]
fn a_restart_that_comes_due_asks_for_its_respawn_and_takes_over_what_waits() {
    let now = Local::now();
    let (engine, server) = waiting_restart(true, |server| {
        (server.restart_enabled, server.respawn_after_restart, server.memory_restart_gb) = (true, true, 1)
    });
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.restart_basis = Some(super::restart_basis(&server));
        entry.restart_warning = Some(schedule::round_countdown(engine.restart_countdown()));
        entry.next_restart = Some(now + TimeDelta::minutes(i64::from(schedule::round_countdown(engine.restart_countdown()))));
        (entry.restart_wanted, entry.restart_memory, entry.restart_timed) = (Some(Instant::now()), true, true);
    }
    let due = engine.live()[0].next_restart;
    engine.run_schedules_at(0, &server, now);
    let live = engine.live();
    assert_eq!(
        (live[0].restart_memory, live[0].restart_timed, live[0].respawn_next_start),
        (false, false, true)
    );
    assert_eq!((live[0].scheduled_restart_due, live[0].restart_handled), (due, due));
    assert!(live[0].next_restart > due);
}

#[test]
fn a_schedule_switched_off_forgets_its_next_restart() {
    let (engine, server) = waiting_restart(false, |_| {});
    {
        let mut live = engine.live();
        (live[0].next_restart, live[0].restart_basis) = (Some(Local::now() + TimeDelta::hours(1)), Some(7));
    }
    engine.run_schedules(0, &server);
    assert!(engine.live()[0].next_restart.is_none() && engine.live()[0].restart_basis.is_none());
}

#[test]
fn a_timed_backup_waits_out_the_start_and_then_a_period() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: "C:\\Ark\\Island".into(),
        ..Server::default()
    };
    let period = Duration::from_secs(u64::from(server.backup_period()) * 60);
    for (ran, state, wait) in [
        (60, State::Running, Some(BACKUP_GRACE - Duration::from_secs(60))),
        (3600, State::Running, Some(period)),
        (3600, State::Stopping, None),
    ] {
        let Some(started) = since(Duration::from_secs(ran)) else { return };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        {
            let mut live = engine.live();
            live[0].state = state;
            live[0].started = Some(started);
            live[0].applied_line = launch::arguments(&server);
            live[0].recovery_run = crate::engine::RunFiles::capture(&server, &live[0].applied_line);
            live[0].next_backup = since(Duration::from_secs(1));
            // No backup of it begins: one is under way.
            live[0].backing_up = true;
            live[0].backup_warning_at = Some(Instant::now());
        }
        let profile = engine.backup_profile(0, "island").unwrap();
        engine.live()[0].backup_target = Some((profile.map.clone(), profile.backups_dir()));
        let before = engine.live()[0].next_backup;
        engine.run_schedules_at(0, &server, Local::now());
        let live = engine.live();
        let waits = live[0]
            .log
            .iter()
            .filter(|line| line.contains("This timed backup waits until the server has run 15 minutes"))
            .count();
        assert_eq!(waits, usize::from(ran == 60));
        assert_eq!(live[0].backup_warning_at.is_some(), state == State::Running);
        match wait {
            // One that couldn't begin is tried again soon.
            Some(wait) if wait == period => {
                assert!(live[0].next_backup > before && live[0].next_backup < Instant::now().checked_add(Duration::from_secs(120)))
            }
            Some(wait) => {
                let left = live[0].next_backup.unwrap().saturating_duration_since(Instant::now());
                assert!(left <= wait && left > wait - Duration::from_secs(10), "{left:?}");
            }
            None => assert_eq!(live[0].next_backup, before, "not while it goes down"),
        }
    }
}

const BACKUP_GRACE: Duration = crate::engine::BACKUP_AFTER_START;

#[test]
fn the_newest_backup_is_looked_for_once_per_map_and_folder() {
    let root = TestDir::new("hub-sup24-scan");
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let profile = engine.backup_profile(0, "island").unwrap();
    let target = (profile.map.clone(), profile.backups_dir());
    {
        let mut live = engine.live();
        // Left of another map's.
        live[0].backup_target = Some(("Old_WP".into(), target.1.clone()));
        live[0].newest_backup = Some(None);
        live[0].next_backup = Some(Instant::now());
        live[0].backup_scan = Some(u64::MAX);
        live[0].backup_scanned = Some((("Old_WP".into(), target.1.clone()), None));
    }
    engine.run_schedules_at(0, &server, Local::now());
    assert_eq!(engine.live()[0].backup_target.as_ref(), Some(&target));
    assert!(engine.live()[0].newest_backup.is_none() && engine.live()[0].next_backup.is_none());
    assert_ne!(engine.live()[0].backup_scan, Some(u64::MAX));
    assert!(
        within(Duration::from_secs(10), || engine.live()[0].backup_scanned.as_ref()
            == Some(&(target.clone(), None))),
        "looked for, and there is none"
    );
    // Found, it decides the first time; with none, that is a minute for each server before it.
    let began = Instant::now();
    engine.run_schedules_at(0, &server, Local::now());
    assert_eq!(engine.live()[0].newest_backup, Some(None));
    let next = engine.live()[0].next_backup.unwrap();
    let period = Duration::from_secs(u64::from(server.backup_period()) * 60);
    let wait = crate::engine::backup_wait(None, Local::now(), period);
    assert!(next >= began + wait && next <= Instant::now() + wait, "{wait:?}");
    assert!(engine.live()[0].backup_scan.is_none());
    // One still out is waited for.
    {
        let mut live = engine.live();
        (live[0].next_backup, live[0].backup_scan) = (None, Some(u64::MAX));
    }
    engine.run_schedules_at(0, &server, Local::now());
    assert!(engine.live()[0].backup_scan == Some(u64::MAX) && engine.live()[0].next_backup.is_none());
}

#[cfg(windows)]
#[test]
fn a_run_that_ended_leaves_nothing_of_itself() {
    let (root, server, engine, _) = read_server("sup24-ended", State::Stopping, |server| server.lock_ini = true);
    std::fs::create_dir_all(server.ini_dir()).unwrap();
    std::fs::write(server.ini_dir().join("GameUserSettings.ini"), "[A]\n").unwrap();
    crate::ini::set_locked(&server.ini_dir(), true);
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.process = Some(ended_process());
        entry.players = vec![logwatch::Player {
            name: "Rex".into(),
            id: "0002".into(),
            profile: String::new(),
        }];
        (entry.countdown, entry.cpu, entry.memory, entry.not_responding, entry.on_loader) = (Some(5), 1.0, 7, true, true);
    }
    engine.watch_process(0, &server);
    let live = engine.live();
    let entry = &live[0];
    assert_eq!(
        (
            entry.state,
            entry.process.is_none(),
            entry.players.len(),
            entry.countdown,
            entry.started
        ),
        (State::Stopped, true, 0, None, None)
    );
    assert_eq!(
        (entry.cpu, entry.memory, entry.not_responding, entry.on_loader),
        (0.0, 0, false, false)
    );
    assert_eq!(entry.log.iter().filter(|line| line.ends_with("Server stopped")).count(), 1);
    assert!(!std::fs::metadata(server.ini_dir().join("GameUserSettings.ini"))
        .unwrap()
        .permissions()
        .readonly());
    drop(live);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_crash_says_how_long_it_ran_and_what_happens_next() {
    let hour = Duration::from_secs(3600);
    let told = |early, ran, kept, quick| end_text(early, ran, kept, quick, false, false);
    assert_eq!(told(false, 11_520, false, None), "Crashed after 3 h 12 min and is stopped.");
    assert_eq!(told(false, 11_520, true, None), "Crashed after 3 h 12 min. Starting it again.");
    assert_eq!(
        told(false, 90, true, Some((1, Duration::ZERO))),
        "Crashed after 1 min. Starting it again."
    );
    assert_eq!(
        told(false, 90, true, Some((2, Duration::from_secs(1200)))),
        "Crashed after 1 min. Starting it again in 20 minutes."
    );
    assert_eq!(
        told(true, 40, true, Some((5, hour * 3))),
        "Crashed 5 times in a row soon after starting. The next tries are 180 minutes apart."
    );
    assert_eq!(
        told(true, 40, false, None),
        "Didn't start. The game closed 40 seconds after it was started."
    );
    assert_eq!(
        told(true, 40, true, Some((1, Duration::ZERO))),
        "Didn't start. The game closed 40 seconds after it was started. Starting it again."
    );
    assert_eq!(
        told(true, 40, true, Some((2, Duration::from_secs(1200)))),
        "Didn't start. The game closed 40 seconds after it was started. Starting it again in 20 minutes."
    );
    assert_eq!(
        end_text(true, 40, false, None, true, true),
        "Didn't start. The game closed 40 seconds after it was started. Its log says the world save is damaged. Restore a backup."
    );
    assert!(end_text(true, 1, false, None, true, false)
        .ends_with("closed 1 second after it was started. ArkAPI doesn't support this game build yet."));
}

#[cfg(windows)]
#[test]
fn a_game_that_crashes_while_closing_as_asked_is_no_crash() {
    let server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        ..Default::default()
    };
    for (auto_start, after) in [
        (false, After::Nothing),
        (true, After::Nothing),
        (true, After::Restart),
        (false, After::Restart),
    ] {
        let server = Server {
            auto_start,
            ..server.clone()
        };
        let engine = scheduled(&server);
        {
            // It saved, was told to exit, and fell over half a minute later.
            let mut live = engine.live();
            live[0].state = State::Stopping;
            live[0].stop_after = Some(after);
            live[0].process = Some(ended_process());
            live[0].started = Some(Instant::now());
            live[0].quick_deaths = 3;
        }
        engine.watch_process(0, &server);
        let live = engine.live();
        assert_eq!(live[0].state, State::Stopped);
        assert!(
            live[0].quick_deaths == 3 * u32::from(auto_start),
            "it doesn't count towards repeated crashes"
        );
        assert!(live[0].down.is_none() && live[0].auto_start_paused_until.is_none());
        drop(live);
        assert!(engine.config().down_marks.is_empty());
        assert!(lock(&engine.notices).list().is_empty(), "and nothing is told");
    }
}

#[cfg(windows)]
#[test]
fn a_crash_while_players_are_counted_down_is_told_once() {
    // What the stop is for, whether Keep running is on, whether it was called off just then, and what is told.
    for (after, auto_start, called_off, told) in [
        (
            After::Scheduled,
            false,
            false,
            ", during its restart countdown. The restart goes ahead.",
        ),
        (
            After::Restart,
            true,
            false,
            ", during its restart countdown. The restart goes ahead.",
        ),
        (
            After::QueueUpdateRestart,
            true,
            false,
            ", during its update countdown. The update goes ahead.",
        ),
        (After::Nothing, false, false, ", during its stop countdown."),
        (After::Nothing, true, false, ", during its stop countdown."),
    ] {
        let Some(started) = since(Duration::from_secs(100)) else { return };
        let (root, server, engine, posted) = read_server("crash-counting", State::Stopping, |s| s.auto_start = auto_start);
        {
            let mut live = engine.live();
            live[0].process = Some(ended_process());
            live[0].started = Some(started);
            live[0].in_countdown = true;
            live[0].countdown = Some(600);
            live[0].stop_after = Some(after);
            live[0].quick_deaths = 1;
            live[0].cancel.store(called_off, Ordering::Release);
        }
        engine.watch_process(0, &server);
        engine.watch_process(0, &server);
        {
            let notices = lock(&engine.notices);
            let rows: Vec<_> = notices.list().iter().collect();
            assert_eq!(rows.len(), 1, "{told}: {rows:?}");
            assert!(
                rows[0].text.starts_with("Crashed after 1 min") && rows[0].text.ends_with(told),
                "{rows:?}"
            );
            assert!(!rows[0].read && rows[0].log.is_some(), "no check shows it, so its row is the news");
        }
        assert!(engine.config().down_marks.is_empty(), "it was going down anyway");
        let live = engine.live();
        assert_eq!(live[0].quick_deaths, u32::from(auto_start), "Keep running has no part in it");
        assert!(live[0].auto_start_paused_until.is_none());
        drop(live);
        assert!(within(Duration::from_secs(10), || has(&posted, told)));
        std::thread::sleep(Duration::from_millis(300));
        let posted = lock(&posted).clone();
        assert_eq!(posted.len(), 1, "{posted:?}");
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(windows)]
#[test]
fn a_crash_in_a_restarts_countdown_is_told_and_marked_and_the_restart_goes_on() {
    let (root, server, engine, _) = read_server("crash-counted", State::Running, |s| s.rcon_enabled = false);
    let mut child = crate::process::hidden("cmd.exe")
        .args(["/D", "/C", "pause"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    engine.live()[0].process = Process::open(child.id());
    engine.stop(0, 30, "", After::Restart);
    assert!(within(Duration::from_secs(10), || engine.live()[0].countdown.is_some()));
    child.kill().unwrap();
    child.wait().unwrap();
    engine.watch_process(0, &server);
    assert!(bad_notice(&engine, "during its restart countdown. The restart goes ahead."));
    assert!(
        within(Duration::from_secs(15), || said(&engine, "so what was planned goes ahead") == 1),
        "{:?}",
        engine.live()[0].log
    );
    let marked = || engine.config().down_marks.get("island").is_some_and(|mark| mark.planned);
    assert!(
        within(Duration::from_secs(5), marked),
        "should this app close before it is up again"
    );
    engine.cancel_all_starts();
    let crashes = |n: &&crate::notices::Notice| n.text.starts_with("Crashed");
    assert_eq!(lock(&engine.notices).list().iter().filter(crashes).count(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_restart_cut_short_by_closing_is_told_by_the_usual_look_at_the_server() {
    let (root, server, engine, posted) = read_server("mark-told", State::Stopped, |_| {});
    let mark = crate::config::DownMark {
        at: 1_000,
        planned: true,
        ..Default::default()
    };
    engine.config().down_marks.insert("island".into(), mark);
    engine.watch_profile(0, &server, Local::now());
    assert!(engine.config().down_marks["island"].told);
    assert!(within(Duration::from_secs(10), || has(
        &posted,
        "Stopped. Ark Server Hub closed during its restart."
    )));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_run_time_that_cannot_be_true_is_left_out() {
    assert_eq!(end_text(false, 0, false, None, false, false), "Crashed and is stopped.");
    assert_eq!(end_text(false, 0, true, None, false, false), "Crashed. Starting it again.");
    assert_eq!(
        end_text(true, 0, false, None, false, false),
        "Didn't start. The game closed soon after it was started."
    );
    assert_eq!(
        countdown_end_text(0, Some(After::Scheduled)),
        "Crashed during its restart countdown. The restart goes ahead."
    );
}

#[cfg(windows)]
#[test]
fn a_crash_keeps_which_log_was_its_own() {
    let server = |endpoint: &str, folder: &str, auto_start| Server {
        name: endpoint.into(),
        endpoint: endpoint.into(),
        folder: folder.into(),
        auto_start,
        ..Default::default()
    };
    let servers = vec![
        server("a", "", false),
        server("twin", "X:/shared", false),
        server("other", "X:/shared", false),
        server("kept", "", true),
    ];
    let engine = Engine::new(
        crate::config::Config {
            servers: servers.clone(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let Some(started) = since(Duration::from_secs(100)) else { return };
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
        entry.process = Some(ended_process());
        entry.started = Some(started);
        entry.log_path = "X:/Logs/ShooterGame_2.log".into();
    }
    // Its new log hasn't been found yet, so the one on record is an earlier run's.
    engine.live()[1].awaited_log = Some(String::new());
    for (index, server) in servers.iter().enumerate() {
        engine.watch_process(index, server);
    }
    let marks = engine.config().down_marks.clone();
    let log = marks["a"].log.clone().unwrap();
    assert!(!marks["a"].planned && log.file == "ShooterGame_2" && log.from + 100_000 <= log.to);
    let unknown = marks["twin"].log.clone().unwrap();
    assert!(
        unknown.file.is_empty() && unknown.from == unknown.to,
        "never the other server's log"
    );
    assert!(!marks.contains_key("kept"), "Keep running starts it again");
    let notices = lock(&engine.notices);
    let of = |endpoint: &str| notices.list().iter().find(|n| n.endpoint == endpoint).cloned().unwrap();
    assert_eq!(of("a").log, Some(log), "the row in Recent opens it too");
    assert!(of("a").read && !of("kept").read, "a check shows the first, so it counts once");
}

#[cfg(windows)]
#[test]
fn a_run_that_closed_over_a_damaged_world_says_so_only_by_its_own_log() {
    const SAID: &str = "[2026.12.23-12.44.42:980][  5]ERROR!!! FAtlasSaveManager::LoadOperationSql: SQL database is corrupt and the save game is compromised! Exiting...\r\n";
    let first = "\u{feff}Log file open, 12/23/26 12:44:30\r\n";
    let filler = "[2026.12.23-12.44.41:583][  5]Added Explorer Note Entry\r\n".repeat(400);
    let chat = "[2026.12.23-12.44.42:980][  5]Amy: ERROR!!! FAtlasSaveManager SQL database is corrupt\r\n";
    for (n, (log, auto_start, awaited, damaged)) in [
        (format!("{first}{filler}{SAID}"), false, None, true),
        (format!("{first}{filler}{SAID}"), true, None, true),
        // Not said, said long before it closed, or by a player.
        (format!("{first}{filler}"), false, None, false),
        (format!("{first}{SAID}{filler}"), false, None, false),
        (format!("{first}{filler}{chat}"), false, None, false),
        (format!("{first}{filler}{}", chat.replace("ERROR", "] ERROR")), false, None, false),
        // Its own log never came, so this is the one of the run before.
        (format!("{first}{filler}{SAID}"), false, Some(first.trim_end().to_owned()), false),
    ]
    .into_iter()
    .enumerate()
    {
        let (root, server, engine, _) = read_server(&format!("damaged-{n}"), State::Starting, |s| s.auto_start = auto_start);
        std::fs::create_dir_all(server.logs_dir()).unwrap();
        std::fs::write(server.logs_dir().join("ShooterGame.log"), log).unwrap();
        {
            let mut live = engine.live();
            live[0].process = Some(ended_process());
            live[0].started = Some(Instant::now());
            live[0].awaited_log = awaited;
        }
        engine.watch_process(0, &server);
        assert_eq!(
            bad_notice(&engine, "Its log says the world save is damaged. Restore a backup."),
            damaged,
            "case {n}"
        );
        assert_eq!(engine.live()[0].world_damaged, damaged, "case {n}");
        let mark = engine.config().down_marks.get("island").cloned();
        assert_eq!(mark.map(|mark| mark.world_damaged), (!auto_start).then_some(damaged), "case {n}");
        engine.cancel_all_starts();
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(windows)]
#[test]
fn an_end_is_told_by_what_the_run_was_doing() {
    // What it was doing, how long it ran, whether it was asked to close from outside, and what is told.
    for (state, ran, asked, told) in [
        (State::Starting, 5, false, "Didn't start. The game closed "),
        (State::Starting, 3600, false, "Crashed after "),
        (State::Running, 5, false, "Crashed after "),
        (State::Running, 5, true, ""),
        (State::Starting, 5, true, ""),
        (State::Stopping, 5, false, ""),
    ] {
        let Some(started) = since(Duration::from_secs(ran)) else { return };
        let (root, server, engine, posted) = read_server("sup24-told", state, |_| {});
        {
            let mut live = engine.live();
            live[0].process = Some(ended_process());
            live[0].started = Some(started);
            live[0].exit_asked = asked;
        }
        engine.watch_process(0, &server);
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        let bad = lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.tone == crate::notices::Tone::Bad)
            .map(|n| n.text.clone())
            .collect::<Vec<_>>();
        assert_eq!(bad.len(), usize::from(!told.is_empty()), "{state:?} {ran} {asked}: {bad:?}");
        assert!(told.is_empty() || bad[0].contains(told), "{state:?} {ran} {asked}: {bad:?}");
        assert_eq!(
            lock(&engine.notices).list().iter().any(|n| n.text == "Stopped"),
            asked && told.is_empty()
        );
        assert_eq!(said(&engine, "Server stopped"), usize::from(told.is_empty()));
        // One post for one end.
        let wanted = if told.is_empty() { "Server offline" } else { told };
        assert!(
            within(Duration::from_secs(20), || has(&posted, wanted)),
            "{state:?} {ran} {asked}: {:?}",
            lock(&posted)
        );
        assert_eq!(lock(&posted).len(), 1, "{:?}", lock(&posted));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_run_over_its_memory_limit_for_long_enough_asks_for_a_restart() {
    for (over, wanted) in [(MEMORY_SAMPLES - 1, true), (MEMORY_SAMPLES - 2, false)] {
        let (root, server, engine, _) = read_server("sup24-memory", State::Running, |server| server.memory_restart_gb = 1);
        {
            let mut live = engine.live();
            (live[0].memory, live[0].memory_over) = (2 << 30, over);
            live[0].last_poll = Some(Instant::now());
        }
        engine.watch_process(0, &server);
        let live = engine.live();
        assert_eq!((live[0].restart_wanted.is_some(), live[0].restart_memory), (wanted, wanted));
        assert_eq!(live[0].memory_over, if wanted { 0 } else { over + 1 });
        assert_eq!(
            live[0]
                .log
                .iter()
                .filter(|line| line.contains("Using more than 1 GB of memory, so the server will restart"))
                .count(),
            usize::from(wanted)
        );
        assert!(live[0].last_sample.is_some());
        drop(live);
        // Looked at again only once the next sample is due.
        engine.live()[0].memory_over = 3;
        engine.watch_process(0, &server);
        assert_eq!(engine.live()[0].memory_over, 3);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_run_is_asked_who_is_on_while_it_can_answer_and_not_too_often() {
    for (state, adopted, counting, asked) in [
        (State::Running, false, false, true),
        (State::Starting, false, false, false),
        (State::Starting, true, false, true),
        (State::Stopping, false, true, true),
        (State::Stopping, true, false, false),
        (State::Stopped, true, true, false),
    ] {
        let (root, server, engine, _) = read_server("sup24-polled", state, |server| server.rcon_enabled = false);
        {
            let mut live = engine.live();
            (live[0].adopted, live[0].in_countdown) = (adopted, counting);
        }
        engine.watch_process(0, &server);
        let first = engine.live()[0].last_poll;
        assert_eq!(first.is_some(), asked, "{state:?} {adopted} {counting}");
        engine.watch_process(0, &server);
        assert_eq!(engine.live()[0].last_poll, first, "not again so soon");
        // This thread asks for every run here, and a poll still out would leave the next one's out.
        assert!(within(Duration::from_secs(5), || {
            POLLS.with_borrow(|polls| polls.as_ref().is_none_or(|polls| !polls.busy()))
        }));
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// A console that answers every login and, a moment later, every command with `reply`.
fn answering(reply: &'static str, after: Duration) -> std::net::SocketAddr {
    answering_once(reply, Arc::new(move || std::thread::sleep(after)))
}

/// A console that answers every login and, once `wait` returns, every command with `reply`.
fn answering_once(reply: &'static str, wait: Arc<dyn Fn() + Send + Sync>) -> std::net::SocketAddr {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let wait = wait.clone();
            std::thread::spawn(move || loop {
                let Ok((id, kind, _)) = crate::rcon::read_packet(&mut stream) else {
                    return;
                };
                let login = kind as u8 == 3;
                if !login {
                    wait();
                }
                if stream
                    .write_all(&crate::rcon::packet(id, if login { 2 } else { 0 }, if login { "" } else { reply }))
                    .is_err()
                {
                    return;
                }
            });
        }
    });
    addr
}

/// A run of this very process with a console at `port`, polled once as `watch_process` does.
fn polled(name: &str, state: State, port: u16, set: impl FnOnce(&mut crate::engine::Live)) -> (PathBuf, Arc<Engine>) {
    let (root, server, engine, _) = read_server(name, state, |server| {
        (server.rcon_enabled, server.rcon_port, server.rcon_password) = (true, port, "pw".into())
    });
    engine.config().server_timeout_minutes = 1;
    {
        let mut live = engine.live();
        live[0].process = Process::open(std::process::id());
        live[0].run_binds = Some(launch::effective(&server));
        live[0].run_password = Some("pw".into());
        set(&mut live[0]);
    }
    engine.watch_process(0, &server);
    (root, engine)
}

#[test]
fn an_answer_gives_the_roster_and_brings_a_server_back() {
    let port = answering("0. Rex, 0002\r\n", Duration::ZERO).port();
    let (root, engine) = polled("sup24-answer", State::Starting, port, |entry| {
        (entry.adopted, entry.not_responding, entry.console_down) = (true, true, true);
        entry.players = vec![
            logwatch::Player {
                name: "Rex".into(),
                id: "0002".into(),
                profile: "Bob".into(),
            },
            logwatch::Player {
                name: "Gone".into(),
                id: "0009".into(),
                profile: String::new(),
            },
        ];
        entry.roster_at = Some(Instant::now());
    });
    assert!(within(Duration::from_secs(20), || engine.live()[0].last_answer.is_some()));
    {
        let live = engine.live();
        let entry = &live[0];
        assert_eq!(
            (entry.state, entry.adopted, entry.not_responding, entry.console_down),
            (State::Running, false, false, false)
        );
        assert_eq!(
            entry
                .log
                .iter()
                .filter(|line| line.contains("The console answered, so the server is up"))
                .count(),
            1
        );
        assert_eq!(
            entry
                .log
                .iter()
                .filter(|line| line.contains("The server is answering again"))
                .count(),
            1
        );
        assert_eq!(entry.players.len(), 1);
        assert_eq!(
            (entry.players[0].id.as_str(), entry.players[0].profile.as_str()),
            ("0002", "Bob"),
            "their in-game name is kept"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// A poll left out because the last one still waits for its answer is asked as soon as that one is over.
#[test]
fn reg_a_poll_left_out_for_a_slow_answer_stays_due() {
    // The answer is held until the poll has been seen left out, however slowly this test runs.
    let held = Arc::new(AtomicBool::new(true));
    let holding = held.clone();
    let wait = move || {
        while holding.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let port = answering_once("0. Rex, 0002\r\n", Arc::new(wait)).port();
    let (root, engine) = polled("sup24-poll-due", State::Running, port, |_| ());
    let server = engine.server(0).unwrap();
    engine.live()[0].last_poll = None;
    engine.watch_process(0, &server);
    assert_eq!(engine.live()[0].last_poll, None, "left out, so still due");
    held.store(false, Ordering::Release);
    assert!(within(Duration::from_secs(20), || {
        engine.watch_process(0, &server);
        engine.live()[0].last_poll.is_some()
    }));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_answer_for_a_run_that_went_changes_nothing() {
    let port = answering("0. Rex, 0002\r\n", Duration::from_secs(2)).port();
    let (root, engine) = polled("sup24-late", State::Running, port, |entry| entry.not_responding = true);
    engine.live()[0].started = Some(Instant::now() + Duration::from_secs(1));
    std::thread::sleep(Duration::from_secs(5));
    let live = engine.live();
    assert!(live[0].last_answer.is_none() && live[0].players.is_empty() && live[0].not_responding);
    drop(live);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_answer_that_comes_after_the_list_changed_is_nobodys() {
    let port = answering("0. Rex, 0002\r\n", Duration::from_secs(2)).port();
    let (root, engine) = polled("sup24-moved-poll", State::Running, port, |entry| entry.not_responding = true);
    engine.config().servers[0].endpoint = "another".into();
    std::thread::sleep(Duration::from_secs(5));
    let live = engine.live();
    assert!(live[0].last_answer.is_none() && live[0].players.is_empty() && live[0].not_responding);
    drop(live);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_run_without_its_console_is_never_called_silent() {
    let (root, engine) = polled("sup24-no-console", State::Running, 1, |entry| {
        entry.last_answer = since(Duration::from_secs(120));
        entry.run_binds.as_mut().unwrap().rcon_enabled = false;
        entry.roster_pending = Some(("x".into(), 1));
    });
    assert!(
        within(Duration::from_secs(20), || engine.live()[0].roster_pending.is_none()),
        "it was looked at"
    );
    std::thread::sleep(Duration::from_millis(500));
    let live = engine.live();
    assert!(!live[0].console_down && !live[0].not_responding);
    drop(live);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_console_silent_for_the_whole_limit_is_told_once() {
    // Nothing listens there. Silent too long, not yet, and one already told of.
    for (n, (ago, told, again)) in [(120, true, false), (5, false, false), (120, false, true)].into_iter().enumerate() {
        let Some(silent) = since(Duration::from_secs(ago)) else { return };
        let (root, engine) = polled(&format!("sup24-silent-{n}"), State::Running, 1, |entry| {
            entry.last_answer = Some(silent);
            entry.not_responding = again;
            entry.roster_pending = Some(("x".into(), 1));
        });
        assert!(within(Duration::from_secs(20), || engine.live()[0].console_down));
        assert!(within(Duration::from_secs(5), || said(
            &engine,
            "The server hasn't answered for 1 minutes"
        ) == usize::from(told)));
        assert_eq!(engine.live()[0].not_responding, told || again);
        assert!(
            engine.live()[0].roster_pending.is_none(),
            "only polls with nothing failing between them count"
        );
        assert!(within(Duration::from_secs(5), || lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.text == "Isn't responding")
            == told));
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Only run by name: it runs copies of a Windows program under the game's name, which another test's server
/// could see (`install_process`).
#[test]
#[ignore = "runs programs named like the game"]
fn slow_sup24_servers_left_running_are_taken_back() {
    use std::process::{Child, Command, Stdio};
    let root = std::env::temp_dir().join(format!("hub-sup24-adopt-{}", crate::config::new_id()));
    let named = |id: &str, port: u16| Server {
        name: id.into(),
        endpoint: id.into(),
        folder: root.join(id).to_string_lossy().into_owned(),
        port,
        rcon_enabled: true,
        ..Server::default()
    };
    let servers = vec![
        named("up", 41001),
        named("starting", 41002),
        named("closing", 41003),
        named("down", 41004),
        named("unnamed", 41005),
        Server {
            port: 41011,
            ..named("shared", 41010)
        },
        Server {
            name: "twin".into(),
            endpoint: "twin".into(),
            port: 41012,
            ..named("shared", 41010)
        },
        // A copy that names no port may be either's, and one with no log has none known to be its own.
        named("pair", 41020),
        Server {
            name: "pair2".into(),
            endpoint: "pair2".into(),
            port: 41022,
            ..named("pair", 41020)
        },
        named("bare", 41030),
        Server {
            name: "bare2".into(),
            endpoint: "bare2".into(),
            port: 41032,
            ..named("bare", 41030)
        },
    ];
    let servers: Vec<Server> = servers
        .into_iter()
        .map(|server| Server {
            lock_ini: server.name == "down",
            ..server
        })
        .collect();
    for server in &servers {
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::create_dir_all(server.log_file().parent().unwrap()).unwrap();
        let _ = std::fs::copy(r"C:\Windows\System32\cmd.exe", server.server_exe());
        std::fs::write(
            server.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\r\nRCONPort=41900\r\nServerAdminPassword=secret\r\n",
        )
        .unwrap();
        crate::ini::set_locked(&server.ini_dir(), server.lock_ini);
    }
    let ready = "Server has completed startup and is now advertising for join.\n";
    let join = "2026.11.04_10.15.00: Rex [UniqueNetId:0002 Platform:None] joined this ARK!\n";
    std::fs::write(servers[0].log_file(), format!("{ready}{join}")).unwrap();
    std::fs::write(servers[1].log_file(), "Log file open, 11/04/26 10:15:00\n").unwrap();
    std::fs::write(servers[2].log_file(), format!("{ready}Closing by request\n")).unwrap();
    std::fs::write(servers[4].log_file(), ready).unwrap();
    // The game puts the map first. A leading /D would look like an invalid save folder
    // and correctly prevent RunFiles from recovering the running profile's file layout.
    // Keep the shell waiting on its input until the test ends it.
    let run = |server: &Server, line: &str| -> Child {
        let mut command = Command::new(server.server_exe());
        command
            .args(line.split_ascii_whitespace())
            .args(["/D", "/K", "rem"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.spawn().unwrap()
    };
    let line = |server: &Server| format!("TheIsland_WP?listen?Port={}?RCONEnabled=True -log", server.port);
    let mut children = vec![
        run(&servers[0], &line(&servers[0])),
        run(&servers[1], &line(&servers[1])),
        run(&servers[2], &line(&servers[2])),
        run(&servers[4], "TheIsland_WP?listen -log"),
        run(&servers[6], &line(&servers[6])),
        run(&servers[7], "TheIsland_WP?listen -log"),
        run(&servers[10], &line(&servers[10])),
    ];
    std::thread::sleep(Duration::from_millis(1500));
    std::fs::write(servers[6].log_file(), log_open_line(0)).unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let engine = Engine::new(
            crate::config::Config {
                servers: servers.clone(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.adopt_running();
        let live = engine.live();
        let pids: Vec<Option<u32>> = live.iter().map(|entry| entry.process.as_ref().map(Process::pid)).collect();
        let own: Vec<u32> = children.iter().map(Child::id).collect();
        assert_eq!(
            pids,
            [
                Some(own[0]),
                Some(own[1]),
                Some(own[2]),
                None,
                Some(own[3]),
                None,
                Some(own[4]),
                None,
                None,
                None,
                Some(own[6])
            ],
            "on a shared install, the one profile whose port it names"
        );
        let states: Vec<State> = live.iter().map(|entry| entry.state).collect();
        assert_eq!(
            states,
            [
                State::Running,
                State::Starting,
                State::Stopping,
                State::Stopped,
                State::Running,
                State::Stopped,
                State::Starting,
                State::Stopped,
                State::Stopped,
                State::Stopped,
                State::Running
            ]
        );
        assert_eq!(
            live.iter().map(|entry| entry.adopted).collect::<Vec<_>>(),
            [false, true, false, false, false, false, true, false, false, false, false]
        );
        assert_eq!(
            live.iter().map(|entry| entry.run_generation).collect::<Vec<_>>(),
            [1, 1, 1, 0, 1, 0, 1, 0, 0, 0, 1]
        );
        assert_eq!(live[0].players.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["0002"]);
        for (index, entry) in live.iter().enumerate() {
            if pids[index].is_none() {
                assert!(entry.log.is_empty() && entry.started.is_none() && entry.run_binds.is_none());
                continue;
            }
            assert!(
                entry.game_seen && entry.started.is_some() && entry.recovery_run.is_some(),
                "{index}"
            );
            assert_eq!(
                entry
                    .log
                    .iter()
                    .filter(|line| line.contains("Reconnected to a server that was already running"))
                    .count(),
                1
            );
            assert!(entry.guessed_line_run.is_none() && !entry.log.iter().any(|line| line.contains("couldn't be read")));
            let binds = entry.run_binds.as_ref().unwrap();
            // Its console port is the settings file's, as its line names none, and one copy runs from the install.
            assert_eq!(
                (binds.rcon_port, binds.guessed, entry.run_password.as_deref()),
                (41900, false, Some("secret")),
                "{index}"
            );
            assert!(entry.applied_ini.iter().any(Option::is_some));
            assert_eq!(entry.timed_since.is_some(), entry.state == State::Running, "{index}");
        }
        assert!(live[0].applied_line.contains("?Port=41001") && !live[0].applied_line.contains("cmd"));
        assert_eq!(
            (live[0].log_path.clone(), live[0].log_pos),
            (servers[0].log_file(), std::fs::metadata(servers[0].log_file()).unwrap().len())
        );
        assert_eq!(
            live[6].log_path,
            servers[6].log_file(),
            "opened since it began, with nothing else running there"
        );
        assert_eq!(
            live[10].log_path,
            PathBuf::new(),
            "no log of the shared install is known to be its own"
        );
        drop(live);
        assert!(
            !std::fs::metadata(servers[3].ini_dir().join("GameUserSettings.ini"))
                .unwrap()
                .permissions()
                .readonly(),
            "a lock left behind is let go"
        );
        assert!(lock(&engine.old_ports).is_empty());
        // A second copy on one install: neither is known to be that server's, so it stays as it was.
        let again = run(&servers[0], &line(&servers[0]));
        children.push(again);
        std::thread::sleep(Duration::from_millis(500));
        let engine = Engine::new(
            crate::config::Config {
                servers: servers.clone(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.adopt_running();
        assert!(engine.live()[0].process.is_none());
        // One this app's record names is.
        let first = Process::open(own[0]).unwrap();
        launch::record_launch(&servers[0], (own[0], first.created().unwrap()), "TheIsland_WP?listen?Port=41001").unwrap();
        let engine = Engine::new(
            crate::config::Config {
                servers: servers.clone(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.adopt_running();
        let live = engine.live();
        assert_eq!(live[0].process.as_ref().map(Process::pid), Some(own[0]));
        assert!(live[0].run_password.is_none(), "its settings file may be the other copy's");
    }));
    for child in &mut children {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = std::fs::remove_dir_all(root);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn a_restart_that_waited_too_long_is_said_to_be_skipped() {
    let Some(long_ago) = since(RESTART_WAIT + Duration::from_secs(1)) else {
        return;
    };
    let engine = two_servers(true);
    {
        let mut config = engine.config();
        config.servers[0].restart_enabled = true;
        for server in &mut config.servers {
            server.endpoint = server.name.clone();
        }
    }
    let servers = engine.config().servers.clone();
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
    }
    engine.live()[0].restart_wanted = Some(long_ago);
    engine.run_schedules(0, &servers[0]);
    assert!(engine.live()[0].restart_wanted.is_none());
    engine.live()[1].bulk_restart = Some(crate::engine::BulkRestart {
        since: long_ago,
        ..crate::engine::BulkRestart::new(false)
    });
    engine.register_restart_auth(
        &servers[1].endpoint,
        crate::engine::RestartAuth::new("operator", "expired", vec!["operate"], || Ok(()), None),
    );
    engine.run_bulk_restart(1, &servers[1]);
    assert!(engine.live()[1].bulk_restart.is_none());
    assert!(engine.peek_restart_auth(&servers[1].endpoint).is_none());
    for name in ["one", "two"] {
        let said = lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.server == name && n.text.contains("was skipped"));
        assert!(said, "{name} is told its restart never happened");
    }
}

#[test]
fn player_sightings_are_saved_off_the_supervisor_thread() {
    let engine = Engine::new(
        crate::config::Config {
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let Some(due) = since(PLAYER_SAVE_EVERY) else { return };
    *lock(&engine.players_unsaved) = Some(due);
    // A save held up, as by a backup on the same drive.
    let held = lock(&engine.save_lock);
    let (done, ended) = std::sync::mpsc::channel();
    let ticking = engine.clone();
    thread::spawn(move || {
        ticking.save_players_when_due();
        let _ = done.send(());
    });
    assert!(
        ended.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the watch over every server waits for the save"
    );
    drop(held);
    assert!(lock(&engine.players_unsaved).is_none());
}

#[test]
fn a_player_backup_that_cant_find_the_saves_is_left_out_with_a_word() {
    let server = Server {
        name: "pri408-players".into(),
        endpoint: "a".into(),
        folder: std::env::temp_dir().join("hub-pri408-players").to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        player_backup: true,
        extra_args: "?AltSaveDirectoryName=..\\x".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[0].applied_line = launch::arguments(&server);
    engine.back_up_players(0, &server, &[("Player".into(), "0408".into(), true)]);
    assert!(
        !lock(&super::PLAYER_JOBS).iter().any(|job| job.server == server.name),
        "there is nothing to copy where the game doesn't save"
    );
    assert!(
        engine.live()[0].log.iter().any(|line| line.contains("?AltSaveDirectoryName")),
        "{:?}",
        engine.live()[0].log
    );
}

#[test]
fn the_one_time_switches_go_off_once_a_start_that_passed_them_is_up() {
    let server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        clear_item_traits: true,
        wipe_tinker_exploit: true,
        wipe_tinker_exploit_no_dinos: true,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let armed = || {
        let s = engine.server(0).unwrap();
        [s.wipe_tinker_exploit, s.wipe_tinker_exploit_no_dinos, s.clear_item_traits]
    };
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].run_generation = 1;
        live[0].applied_line = launch::arguments(&server);
    }
    engine.finish_one_shots(0, &server);
    assert_eq!(armed(), [true; 3], "a start that never comes up keeps them for the next");
    engine.live()[0].state = State::Running;
    engine.finish_one_shots(0, &server);
    assert_eq!(armed(), [false; 3], "passed by a start that is up");
    assert!(
        lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.server == "Island" && n.text.contains("switched off")),
        "the bell says so"
    );
    assert_eq!(
        launch::arguments(&engine.server(0).unwrap()),
        engine.live()[0].applied_line,
        "nothing is waiting for a restart"
    );
    // Ticked again for the next start: this run has had its turn.
    engine.config().servers[0].clear_item_traits = true;
    engine.finish_one_shots(0, &server);
    assert_eq!(armed(), [false, false, true]);
    assert_ne!(
        launch::arguments(&engine.server(0).unwrap()),
        engine.live()[0].applied_line,
        "and that does wait for one"
    );
    // Ticked while it ran without it, so the start never passed it.
    engine.live()[0].run_generation = 2;
    engine.finish_one_shots(0, &server);
    assert_eq!(armed(), [false, false, true], "not on this run's launch line");
}

#[test]
fn a_copy_of_a_server_never_inherits_an_armed_one_time_switch() {
    let mut copy = Server {
        clear_item_traits: true,
        wipe_tinker_exploit: true,
        wipe_tinker_exploit_no_dinos: true,
        ..Server::default()
    };
    launch::give_copy_ports(&crate::config::Config::default(), &mut copy, &[]);
    assert!(!copy.clear_item_traits && !copy.wipe_tinker_exploit && !copy.wipe_tinker_exploit_no_dinos);
}

#[test]
fn a_restart_inside_its_countdown_as_the_app_opens_still_happens() {
    let now = Local::now();
    let at = (now + TimeDelta::minutes(11)).format("%H:%M").to_string();
    let server = Server {
        restart_enabled: true,
        restart_days: schedule::ALL_DAYS,
        auto_times: false,
        manual_times: vec![at],
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            restart_countdown: 30,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.run_schedules_at(0, &server, now);
    let live = engine.live();
    assert_eq!(live[0].state, State::Stopping, "the countdown begins now, with less notice");
    assert!(
        live[0].next_restart.is_some_and(|next| next > now + TimeDelta::hours(20)),
        "and the next one is tomorrow's"
    );
}

#[test]
fn keep_running_starts_one_server_at_a_time() {
    let root = TestDir::new("hub-herd");
    let servers: Vec<Server> = ["one", "two"]
        .iter()
        .map(|name| {
            let server = Server {
                name: (*name).into(),
                endpoint: (*name).into(),
                folder: root.join(name).to_string_lossy().into_owned(),
                auto_start: true,
                ..Server::default()
            };
            std::fs::create_dir_all(server.program().parent().unwrap()).unwrap();
            std::fs::write(server.program(), "not a program").unwrap();
            // Refused before anything is launched.
            steam::mark_repair(Path::new(&server.folder)).unwrap();
            server
        })
        .collect();
    let engine = Engine::new(
        crate::config::Config {
            servers: servers.clone(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    for entry in engine.live().iter_mut() {
        entry.offline_since = since(AUTO_START_DELAY + Duration::from_secs(1));
    }
    engine.start_available.store(0, Ordering::Relaxed);
    for (index, server) in servers.iter().enumerate() {
        engine.auto_start(index, server);
    }
    assert!(lock(&engine.last_auto_start).is_none(), "no workers during memory pressure");
    engine.start_available.store(u64::MAX, Ordering::Relaxed);
    for (index, server) in servers.iter().enumerate() {
        engine.auto_start(index, server);
    }
    assert_eq!(
        engine.live().iter().filter(|entry| entry.offline_since.is_none()).count(),
        1,
        "the second waits its turn"
    );
    thread::sleep(Duration::from_millis(300));
}

#[test]
fn a_profile_backup_waits_for_a_busy_saves_folder() {
    let root = TestDir::new("hub-busy-profile");
    let (saves, folder) = (root.join("saves"), root.join("profiles"));
    std::fs::create_dir_all(&saves).unwrap();
    let id = "0002abcdefabcdefabcdefabcdefabcd";
    std::fs::write(saves.join(format!("{id}.arkprofile")), b"profile").unwrap();
    let job = |tries: u32| PlayerJob {
        due: Instant::now(),
        saves: saves.clone(),
        folder: folder.clone(),
        server: "x".into(),
        owner: None,
        keep: 5,
        player: "Rex".into(),
        id: id.into(),
        joined: true,
        tries,
    };
    let held = crate::engine::FileClaim::take(&[&saves]).unwrap();
    let again = super::run_player_job(job(0)).expect("put back while a world backup holds the saves folder");
    assert!(again.due > Instant::now(), "after a wait");
    assert!(super::run_player_job(job(10_000)).is_none(), "but not for ever");
    drop(held);
    assert!(super::run_player_job(again).is_none());
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "made once the folder is free");
}

#[test]
fn a_timed_wipe_that_cannot_run_is_said_once_and_waits_an_interval() {
    let server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        dino_wipe: true,
        dino_wipe_minutes: 60,
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    // Up, with a world whose path couldn't be worked out, which lasts the whole run.
    engine.live()[0].state = State::Running;
    engine.live()[0].next_dino_wipe = since(Duration::from_secs(1));
    engine.wipe_dinos(0, &server);
    assert!(
        engine.live()[0]
            .next_dino_wipe
            .is_some_and(|at| at > Instant::now() + Duration::from_secs(3000)),
        "tried again after an interval, not every second"
    );
    assert!(bad_notice(&engine, "world's path is unknown"), "and the reason is said");
}

#[test]
fn a_settings_backup_refused_the_folder_is_tried_again_soon() {
    let root = TestDir::new("hub-zip-claim");
    let server = Server {
        endpoint: "a".into(),
        settings_backup: true,
        settings_backup_minutes: 600,
        folder: root.join("server").to_string_lossy().into_owned(),
        backup_dir: root.join("backups").to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.ini_dir()).unwrap();
    std::fs::write(server.ini_dir().join("Game.ini"), "[x]").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].next_settings_backup = since(Duration::from_secs(1));
    let held = crate::engine::FileClaim::take(&[&server.ini_dir()]).unwrap();
    engine.back_up_settings(0, &server);
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.live()[0].settings_zip && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    drop(held);
    let next = engine.live()[0].next_settings_backup.expect("still planned");
    assert!(next < Instant::now() + Duration::from_secs(300), "not a whole interval later");
}

#[test]
fn a_console_this_app_cannot_log_in_to_says_nothing_about_the_server() {
    let server = Server {
        endpoint: "a".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            server_timeout_minutes: 1,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].process = Process::open(std::process::id());
        // Taken over with no verified password.
        live[0].run_binds = Some(launch::effective(&server));
        live[0].run_password = None;
        live[0].last_answer = since(Duration::from_secs(120));
    }
    engine.watch_process(0, &server);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !engine.live()[0].console_down && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let live = engine.live();
    assert!(live[0].console_down, "the poll came back");
    assert!(!live[0].not_responding, "the game may well be fine");
}

#[test]
fn a_server_being_backed_up_for_its_update_lets_the_next_go_first() {
    let servers: Vec<Server> = ["a", "b"]
        .map(|id| Server {
            endpoint: id.into(),
            ..Server::default()
        })
        .to_vec();
    let engine = Engine::new(
        crate::config::Config {
            servers,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.live()[0].backing_up = true;
    engine.live()[0].update_backup = Some(crate::engine::UpdateBackup::begun(0));
    let refill = || lock(&engine.queue).extend([Queued::Update(0, false), Queued::Update(1, false)]);
    let left = || lock(&engine.queue).drain(..).map(|queued| queued.index()).collect::<Vec<_>>();
    refill();
    engine.pump_queue();
    assert_eq!(left(), [0], "its update would be refused while its backup runs, and lost");
    // It isn't waited for without end.
    std::thread::sleep(crate::roots::waits().backup_wait + Duration::from_millis(100));
    *lock(&engine.next_queue_run) = None;
    refill();
    engine.pump_queue();
    assert_eq!(left(), [1]);
}

#[test]
fn a_flapping_public_address_never_restarts_and_a_steady_change_restarts_once() {
    let run = |seen: &[(&str, bool)]| {
        let (mut known, mut candidate) = (None, None);
        seen.iter()
            .filter(|(ip, confirmed)| ip_change(&mut known, &mut candidate, ip, *confirmed))
            .count()
    };
    assert_eq!(
        run(&[("A", true), ("B", true), ("A", true), ("B", true), ("A", true)]),
        0,
        "dual WAN or a flapping VPN"
    );
    assert_eq!(
        run(&[("A", true), ("B", true), ("B", true), ("B", true)]),
        1,
        "a real change restarts once"
    );
    assert_eq!(
        run(&[("A", true), ("B", false), ("B", false), ("B", false)]),
        0,
        "one service alone never restarts"
    );
    assert_eq!(
        run(&[("A", true), ("B", true), ("B", false), ("B", true)]),
        1,
        "an unconfirmed answer in between changes nothing"
    );
    assert_eq!(run(&[("A", false), ("A", false)]), 0, "no address was ever confirmed");
}

#[test]
fn an_unconfirmed_address_never_takes_the_place_of_a_confirmed_one() {
    let engine = Engine::new(
        crate::config::Config {
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let mut watch = (None, None);
    let mut shown = |ip: &str, confirmed| {
        engine.public_ip_seen(&mut watch, ip, confirmed);
        lock(&engine.public_ip).clone().unwrap()
    };
    assert_eq!(shown("A", false), "A", "better than none");
    assert_eq!(shown("B", false), "B", "no better, and newer");
    assert_eq!(shown("C", true), "C");
    assert_eq!(
        shown("A", false),
        "C",
        "one service alone, perhaps a captive portal, could unmask the real address"
    );
    assert_eq!(shown("D", true), "D");
}

#[test]
fn the_window_never_holds_the_address_while_it_waits_for_a_check() {
    let engine = Engine::new(
        crate::config::Config {
            no_save: true,
            ..Default::default()
        },
        false,
    );
    *lock(&engine.public_ip) = Some("A".into());
    // A check in progress: it holds the watch, and takes the address next.
    let watch = lock(&IP_WATCH);
    let (window, drawn) = (engine.clone(), std::sync::mpsc::channel());
    thread::spawn(move || drawn.0.send(window.public_ip_shown()));
    thread::sleep(Duration::from_millis(200));
    let free = engine.public_ip.try_lock().is_ok();
    drop(watch);
    assert!(drawn.1.recv_timeout(Duration::from_secs(5)).unwrap().is_some());
    assert!(free, "each would wait for the other for ever, and the window would freeze");
}

/// With no SteamCMD, an update check used to leave its server due at once, so every pass started a thread for it.
#[test]
fn reg_a_check_that_finds_no_steamcmd_waits_like_any_other() {
    let root = std::env::temp_dir().join(format!("hub-no-steamcmd-{}", crate::config::new_id()));
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: root.to_string_lossy().into_owned(),
        auto_update: false,
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), "").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    engine.check_for_update(0, &server);
    assert!(within(Duration::from_secs(5), || !engine.update_checking.load(Ordering::Relaxed)));
    let next = engine.live()[0].update_check_at(&server);
    assert!(
        next.is_some_and(|at| at > Instant::now() + Duration::from_secs(60)),
        "due again at once: {next:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// One that only updates on its scheduled restart is held back by the first installation of Update all as well, so it
/// has to be let go as well.
#[test]
fn a_server_without_auto_update_stops_waiting_once_the_first_installation_is_up() {
    let root = TestDir::new("hub-first-wait");
    let servers = ["first", "island"].map(|id| Server {
        name: id.into(),
        endpoint: id.into(),
        folder: root.join(id).to_string_lossy().into_owned(),
        restart_update: true,
        auto_update: false,
        ..Server::default()
    });
    let server = servers[1].clone();
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), "").unwrap();
    std::fs::create_dir_all(root.join("island/steamapps")).unwrap();
    std::fs::write(root.join("island/steamapps/appmanifest_2430930.acf"), "\"buildid\"\t\t\"5\"\n").unwrap();
    let steamcmd = root.join("steamcmd.txt");
    std::fs::write(&steamcmd, "not a program").unwrap();
    let engine = Engine::new(
        crate::config::Config {
            servers: servers.into(),
            no_save: true,
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            ..Default::default()
        },
        false,
    );
    *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
    let check = || {
        engine.live()[1].last_update_check = None;
        engine.live()[1].next_update_check = None;
        engine.check_for_update(1, &server);
        assert!(within(Duration::from_secs(5), || engine.live()[1].last_update_check.is_some()
            && !engine.update_checking.load(Ordering::Relaxed)));
    };
    engine.live()[1].first_wait = Some(crate::engine::FirstWait {
        endpoint: "first".into(),
        build: Some("5".into()),
        until: Instant::now() + Duration::from_secs(60 * 60),
    });
    check();
    assert!(engine.live()[1].first_wait.is_some(), "the first one is still down");
    std::fs::create_dir_all(root.join("first/steamapps")).unwrap();
    std::fs::write(root.join("first/steamapps/appmanifest_2430930.acf"), "\"buildid\"\t\t\"5\"\n").unwrap();
    engine.live()[0].state = State::Running;
    engine.live()[0].event_counts[Event::Ready.slot()] = 1;
    check();
    assert!(within(Duration::from_secs(5), || engine.live()[1].first_wait.is_none()));
}

#[test]
fn reg_f5_running_servers_are_sampled_by_id_with_no_lock_held_while_written() {
    let dir = TestDir::new("hub-history-sampling");
    let named = |name: &str, endpoint: &str| Server {
        name: name.into(),
        endpoint: endpoint.into(),
        ..Server::default()
    };
    let config = crate::config::Config {
        servers: vec![named("Up", "up"), named("Down", "down"), named("No id", "")],
        ..Default::default()
    };
    let engine = Engine::new(config, false);
    engine.record_history();
    assert!(!dir.exists(), "nothing is kept until a place is given");
    {
        let mut live = engine.live();
        for entry in live.iter_mut() {
            (entry.state, entry.cpu, entry.memory) = (State::Running, 12.5, 4096);
        }
        live[0].players = vec![
            crate::logwatch::Player {
                name: "A".into(),
                id: "1".into(),
                profile: String::new(),
            };
            3
        ];
        live[1].state = State::Stopped;
    }
    engine.history.keep_at(dir.join("history.db"));
    let written = Arc::new(AtomicBool::new(false));
    let (weak, seen) = (Arc::downgrade(&engine), written.clone());
    *lock(&engine.history.before_write) = Some(Box::new(move || {
        let engine = weak.upgrade().unwrap();
        assert!(
            engine.config.try_lock().is_ok(),
            "the settings lock isn't held while the history is written"
        );
        assert!(engine.live.try_lock().is_ok(), "nor the live lock");
        seen.store(true, Ordering::SeqCst);
    }));
    engine.record_history();
    assert!(written.load(Ordering::SeqCst));
    let read = |endpoint: &str| engine.history.read(endpoint, 3600, 60, Utc::now().timestamp() + 1).unwrap();
    let up = read("up");
    assert_eq!((up.samples, up.latest), (1, Some([3.0, 12.5, 4096.0])));
    assert_eq!(read("down").samples, 0, "a stopped server isn't sampled");
    assert_eq!(read("").samples, 0, "nor one with no lasting id");
    engine.record_history();
    assert_eq!(read("up").samples, 1, "a minute apart");

    for entry in engine.live().iter_mut() {
        entry.state = State::Stopped;
    }
    engine.remove_server(0).unwrap();
    engine.record_history();
    assert_eq!(read("up").samples, 0, "its history goes with it");
    drop(engine);
}

#[test]
fn reg_f5_a_stalled_history_write_holds_up_no_other_global_work() {
    let dir = TestDir::new("hub-history-stalled");
    let engine = Engine::new(crate::config::Config::default(), false);
    engine.history.keep_at(dir.join("history.db"));
    let (entered_tx, entered) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    *lock(&engine.history.before_write) = Some(Box::new(move || {
        entered_tx.send(()).unwrap();
        let _ = lock(&held).recv();
    }));
    let globals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = globals.clone();
    *lock(&engine.pretend_supervise_globals) = Some(Arc::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    // A removed server's rows waiting to go make the history worker write at once.
    engine.history.forget("removed");
    let mut supervisor = Supervisor::default();
    supervisor.dispatch(&engine, Instant::now(), None);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_for(supervisor.global.as_ref().unwrap());
    for pass in 2..=3 {
        supervisor.dispatch(&engine, Instant::now(), None);
        wait_for(supervisor.global.as_ref().unwrap());
        assert_eq!(globals.load(Ordering::SeqCst), pass, "restart turns and player saves go on");
    }
    assert!(supervisor.history.as_ref().unwrap().busy(), "while the history write is still held");
    release.send(()).unwrap();
    wait_for(supervisor.history.as_ref().unwrap());
    drop(supervisor);
}

#[test]
fn stopping_one_sibling_keeps_shared_ini_locked_until_all_locked_siblings_stop() {
    let dir = TestDir::new("hub-shared-ini-lock");
    let folder = dir.to_string_lossy().into_owned();
    let make = |name: &str, endpoint: &str| Server {
        name: name.into(),
        endpoint: endpoint.into(),
        folder: folder.clone(),
        lock_ini: true,
        ..Server::default()
    };
    let a = make("Alpha", "ep-a");
    let b = make("Beta", "ep-b");
    std::fs::create_dir_all(a.ini_dir()).unwrap();
    let game_ini = a.ini_dir().join("Game.ini");
    std::fs::write(&game_ini, "[/script/shootergame.shootergamemode]\n").unwrap();
    crate::ini::set_locked(&a.ini_dir(), true);
    assert!(std::fs::metadata(&game_ini).unwrap().permissions().readonly());

    let engine = Engine::new(
        crate::config::Config {
            servers: vec![a.clone(), b.clone()],
            no_save: true,
            ..Default::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Stopped;
        live[1].state = State::Running;
    }
    let end = || RunEnd {
        failure: None,
        outside: false,
        unused: false,
        quick: None,
        ..RunEnd::default()
    };
    engine.tell_run_end(0, &a, false, end());
    assert!(
        std::fs::metadata(&game_ini).unwrap().permissions().readonly(),
        "stopping Alpha must not unlock INI while Beta is still running on the same install"
    );
    engine.live()[1].state = State::Stopped;
    engine.tell_run_end(1, &b, false, end());
    assert!(
        !std::fs::metadata(&game_ini).unwrap().permissions().readonly(),
        "stopping the last running sibling unlocks the shared INI"
    );
}

#[cfg(windows)]
#[test]
fn a_crash_in_a_countdown_that_was_called_off_leaves_nobody_untold() {
    for (called_off, plugins, auto_start) in [(true, false, false), (true, false, true), (false, true, false), (false, true, true)] {
        let Some(started) = since(Duration::from_secs(100)) else { return };
        let (root, server, engine, posted) = read_server("crash-called-off", State::Stopping, |s| s.auto_start = auto_start);
        {
            let mut live = engine.live();
            live[0].process = Some(ended_process());
            live[0].started = Some(started);
            live[0].in_countdown = true;
            live[0].stop_after = Some(After::Nothing);
            live[0].plugin_maintenance = plugins;
            live[0].auto_start_paused_until = Some(Instant::now() + Duration::from_secs(1200));
            live[0].cancel.store(called_off, Ordering::Release);
        }
        engine.watch_process(0, &server);
        let told = if auto_start { ". Starting it again." } else { " and is stopped." };
        assert!(bad_notice(&engine, told), "{:?}", lock(&engine.notices).list());
        assert_eq!(
            engine.config().down_marks.contains_key("island"),
            !auto_start,
            "Needs attention shows it"
        );
        assert!(engine.live()[0].auto_start_paused_until.is_none(), "nobody wanted it down");
        assert!(within(Duration::from_secs(10), || has(&posted, told)));
        let _ = std::fs::remove_dir_all(root);
    }
}
