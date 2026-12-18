//! Exercise the real startup reservations and restart queue without launching a game or contacting Steam.
use super::*;

const GIB: u64 = 1 << 30;

fn cluster() -> Arc<Engine> {
    let servers = (0..12)
        .map(|i| Server {
            endpoint: format!("map-{i}"),
            port: 7777 + i,
            rcon_enabled: false,
            ..Server::default()
        })
        .collect();
    let engine = Engine::new(
        Config {
            servers,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.start_available.store(128 * GIB, Ordering::Relaxed);
    engine
}

fn reserve(engine: &Engine, index: usize) -> Result<(), String> {
    engine.reserve_start(index, &engine.server(index).unwrap())
}

// Admission only reads the age up to the spacing threshold. A fresh Windows
// runner can have less uptime than the virtual replay. Keep the full virtual
// duration for memory, readiness, learning and completion time below.
fn replay_start(age: Duration) -> Instant {
    Instant::now() - age.min(startup::LAUNCH_GAP)
}

fn loading(engine: &Engine, index: usize) {
    let mut live = engine.live();
    let entry = &mut live[index];
    entry.launching = false;
    entry.started = Some(replay_start(startup::LAUNCH_GAP));
    entry.memory = 8 * GIB;
}

#[test]
fn the_dashboard_and_worker_budget_for_the_map_that_can_actually_start() {
    let engine = cluster();
    engine.start_available.store(22 * GIB, Ordering::Relaxed);
    engine.start_cpu_limit.store(4, Ordering::Relaxed);
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].started = Some(replay_start(startup::LAUNCH_GAP));
        live[0].memory = 8 * GIB;
        live[0].load_peak = 8 * GIB;
        live[0].last_load = Some(Duration::from_secs(100));
        live[1].load_peak = 8 * GIB;
        live[1].backing_up = true;
        live[1].update_backup = Some(UpdateBackup::begun(0));
        live[2].load_peak = 20 * GIB;
    }
    lock(&engine.queue).extend([Queued::StartOnly(1), Queued::StartOnly(2)]);
    assert!(engine.start_wait_reason().unwrap().contains("31.0 GiB"));
    engine.pump_queue();
    assert_eq!(lock(&engine.queue).len(), 2, "the larger map must not claim the worker");
    engine.live()[1].backing_up = false;
    assert!(engine.start_wait_reason().is_none());
}

#[test]
fn twelve_maps_fill_and_refill_three_slots_without_waiting_for_a_whole_batch() {
    let engine = cluster();
    for i in 0..12 {
        if i >= 3 {
            assert_eq!(
                reserve(&engine, i),
                Err(startup::START_PAUSED.into()),
                "three maps are still loading"
            );
            engine.live()[i - 3].state = State::Running;
        }
        reserve(&engine, i).unwrap();
        if i < 11 {
            assert_eq!(reserve(&engine, i + 1), Err(startup::START_PAUSED.into()), "launch still attaching");
            let mut live = engine.live();
            live[i].launching = false;
            live[i].started = Some(Instant::now());
            live[i].memory = 8 * GIB;
            drop(live);
            assert_eq!(
                reserve(&engine, i + 1),
                Err(startup::START_PAUSED.into()),
                "too soon after attachment"
            );
        }
        loading(&engine, i);
    }
    let live = engine.live();
    assert_eq!(live.iter().filter(|entry| entry.state == State::Running).count(), 9);
    assert_eq!(live.iter().filter(|entry| entry.state == State::Starting).count(), 3);
    assert!(live.iter().all(|entry| entry.run_generation == 1));
}

#[test]
fn twelve_map_simulation_scales_from_one_to_three_as_headroom_increases() {
    // Replay the admission policy every ten seconds. Each simulated map takes
    // two minutes to become ready and has already used 8 GiB by the next poll.
    // These are controlled inputs, not wall-clock measurements of an ASA host.
    for (available, peak, finish) in [(19, 1, 1440), (20, 2, 730), (24, 3, 500)] {
        let engine = cluster();
        engine.start_available.store(available * GIB, Ordering::Relaxed);
        let mut launches = Vec::new();
        let mut max_loading = 0;
        let mut finished = None;
        for now in (0..=1440_u64).step_by(10) {
            {
                let mut live = engine.live();
                for (index, &at) in launches.iter().enumerate() {
                    let age = now - at;
                    live[index].started = Some(replay_start(Duration::from_secs(age)));
                    if age >= 120 {
                        live[index].state = State::Running;
                    }
                }
                if live.iter().all(|entry| entry.state == State::Running) {
                    finished = Some(now);
                    break;
                }
            }
            if launches.len() < 12 && !engine.start_paused() {
                reserve(&engine, launches.len()).unwrap();
                loading(&engine, launches.len());
                launches.push(now);
            }
            max_loading = max_loading.max(engine.live().iter().filter(|entry| entry.state == State::Starting).count());
        }
        assert_eq!((max_loading, finished), (peak, Some(finish)), "{available} GiB available");
    }
}

// Running memory reduces available RAM, but only measurements taken during
// startup contribute to the cold-map estimate after this map is ready.
fn replay_load(engine: &Engine, entry: &mut Live, server: &Server, age: u64, size: u64, ready: u64) -> u64 {
    let elapsed = Duration::from_secs(age);
    entry.started = Some(replay_start(elapsed));
    entry.memory = size.min(age / 10 * 4) * GIB;
    if entry.state == State::Starting {
        entry.measure_load_peak(entry.memory);
        if age >= ready {
            entry.state = State::Running;
            engine.finish_learning(entry, elapsed, server, true, false).unwrap();
        }
    }
    entry.memory
}

#[test]
fn recovery_replay_accounts_for_resident_maps_and_slower_concurrent_loads() {
    // The dashboard advanced by four maps in 1,402 seconds. Use the rounded
    // cadence as a proxy, then model contention. No Steam or countdown time.
    let sizes = [12, 8, 8, 12, 12, 12, 8, 8, 12, 8, 8, 12];
    let mixed = [900, 300, 500, 240, 400, 360, 540, 300, 410, 240, 335, 460];
    for (initial, limit, load_seconds, expected) in [
        (136, 1, [351; 12], 4212),
        (136, 2, [404; 12], 2434),
        (136, 2, [456; 12], 2746),
        (136, 3, [456; 12], 2280),
        (136, 3, [561; 12], 2805),
        (192, 3, [456; 12], 1844),
        (192, 3, [561; 12], 2264),
        (136, 1, mixed, 4985),
        (136, 2, mixed, 2580),
        (136, 3, mixed, 1910),
    ] {
        let engine = cluster();
        engine.config().max_parallel_starts = limit;
        let servers = engine.config().servers.clone();
        let mut launches = Vec::new();
        let mut finished = None;
        for now in 0..=5000_u64 {
            let mut available = initial * GIB;
            {
                let mut live = engine.live();
                for (index, &at) in launches.iter().enumerate() {
                    available -= replay_load(
                        &engine,
                        &mut live[index],
                        &servers[index],
                        now - at,
                        sizes[index],
                        load_seconds[index],
                    );
                }
                if live.iter().all(|entry| entry.state == State::Running) {
                    finished = Some(now);
                    break;
                }
            }
            engine.start_available.store(available, Ordering::Relaxed);
            if launches.len() < 12 && !engine.start_paused() {
                reserve(&engine, launches.len()).unwrap();
                loading(&engine, launches.len());
                launches.push(now);
            }
        }
        assert_eq!(finished, Some(expected), "{initial} GiB, {limit} slots, {load_seconds:?}s");
        if load_seconds == mixed && limit == 3 {
            assert_eq!(launches[3], 310, "a free slot was reused while the 15-minute map was still loading");
        }
    }
}

#[test]
fn fifteen_minute_recovery_includes_serial_preparation_and_real_resource_gates() {
    // Virtual seconds. Sampled memory rises during loading and stays in use
    // afterwards. Steam/sync is serialized. All launches go through reserve_start.
    let sizes = [12, 8, 8, 12, 12, 12, 8, 8, 12, 8, 8, 12];
    let mixed = [900, 540, 500, 460, 410, 400, 360, 335, 300, 300, 240, 240];
    for (ram, slots, warm, download, sync, times, expected) in [
        (192, 12, false, 60, 15, [561; 12], 801),
        (160, 12, true, 60, 15, [561; 12], 801),
        (136, 8, true, 0, 0, [351; 12], 762),
        (136, 8, false, 0, 0, [351; 12], 1083),
        (192, 12, false, 0, 0, mixed, 900),
        (192, 12, false, 60, 15, mixed, 975),
        (192, 12, false, 60, 30, [561; 12], 981),
    ] {
        let engine = cluster();
        engine.start_cpu_limit.store(slots, Ordering::Relaxed);
        let servers = engine.config().servers.clone();
        if warm {
            // Train through a completed run, then rebuild the live entries
            // from history as the Hub does when reopening a saved profile.
            let mut live = engine.live();
            for (i, server) in servers.iter().enumerate() {
                engine.startup_history.begin(&mut live, i, server);
                live[i].measure_load_peak(sizes[i] * GIB);
                engine
                    .finish_learning(&mut live[i], Duration::from_secs(351), server, true, true)
                    .unwrap();
                live[i] = Live::default();
                engine.startup_history.restore(server, &mut live[i]);
            }
        }
        let mut launches = Vec::new();
        let mut next = download + sync;
        let mut finish = None;
        for now in 0..=2000_u64 {
            let mut available = ram * GIB;
            {
                let mut live = engine.live();
                for (i, &at) in launches.iter().enumerate() {
                    let entry = &mut live[i];
                    available -= replay_load(&engine, entry, &servers[i], now - at, sizes[i], times[i]);
                    if entry.state == State::Running {
                        // Model confirmed empty running maps throughout this replay.
                        entry.roster_at = Some(Instant::now());
                    }
                }
                if live.iter().all(|entry| entry.state == State::Running) {
                    finish = Some(now);
                    break;
                }
            }
            engine.start_available.store(available, Ordering::Relaxed);
            if launches.len() < 12 && now >= next && !engine.start_paused_for(launches.len()) {
                reserve(&engine, launches.len()).unwrap();
                loading(&engine, launches.len());
                launches.push(now);
                next = now + sync;
            }
        }
        assert_eq!(
            finish,
            Some(expected),
            "{ram} GiB / {slots} slots / warm={warm}, starts {launches:?}"
        );
    }
}

#[test]
fn start_all_clock_follows_claims_and_only_counts_matching_ready_signals() {
    let engine = cluster();
    let identities: Vec<_> = engine
        .config()
        .servers
        .iter()
        .map(|s| (s.endpoint.clone(), s.folder.clone()))
        .collect();
    engine.start_all_known(None, &identities, &[true; 12]);
    engine.cancel_waiting(7);
    assert!(engine.live()[7].start_batch.is_none());
    let mut live = engine.live();
    for (i, ready) in [(3, 1), (1, 2)] {
        let entry = &mut live[i];
        let plan = PlannedStart::new(i, &identities[i].0, None);
        plan.claim(entry);
        BatchMember::claim(entry, &Queued::Start(i));
        entry.start_batch.as_mut().unwrap().requeue(plan.token);
        let second = PlannedStart::new(i, &identities[i].0, None);
        second.claim(entry);
        BatchMember::claim(entry, &Queued::StartOnly(i));
        entry.run_generation += 1;
        BatchMember::reserve(entry, Some(second.token));
        assert!(BatchMember::ready(entry).unwrap().contains(&format!("{ready}/12")));
        assert!(BatchMember::ready(entry).is_none());
    }
    BatchMember::reserve(&mut live[4], None);
    assert!(BatchMember::ready(&mut live[4]).is_none());
    let entry = &mut live[5];
    let plan = PlannedStart::new(5, "map-5", None);
    plan.claim(entry);
    BatchMember::claim(entry, &Queued::Start(5));
    BatchMember::reserve(entry, Some(plan.token));
    entry.run_generation += 1;
    assert!(BatchMember::ready(entry).is_none());
}

#[test]
fn start_all_orders_only_new_requests_by_recent_load_time() {
    let engine = cluster();
    let identities: Vec<_> = engine
        .config()
        .servers
        .iter()
        .map(|s| (s.endpoint.clone(), s.folder.clone()))
        .collect();
    lock(&engine.queue).push_back(Queued::Start(1));
    engine.live()[4].last_load = Some(Duration::from_secs(300));
    engine.live()[8].last_load = Some(Duration::from_secs(900));
    engine.start_all_known(None, &identities, &[true; 12]);
    let order: Vec<_> = lock(&engine.queue).iter().map(Queued::index).collect();
    assert_eq!(order.len(), 12);
    assert_eq!(&order[..3], &[1, 8, 4]);
}

#[test]
fn concurrent_requests_cannot_both_take_the_last_available_slot() {
    let engine = cluster();
    for i in 0..2 {
        reserve(&engine, i).unwrap();
        loading(&engine, i);
    }
    let gate = Arc::new(std::sync::Barrier::new(2));
    let workers = [2, 3].map(|i| {
        let engine = engine.clone();
        let gate = gate.clone();
        thread::spawn(move || {
            gate.wait();
            reserve(&engine, i)
        })
    });
    let results = workers.map(|worker| worker.join().unwrap());
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(results.contains(&Err(startup::START_PAUSED.into())));
}

#[test]
fn eight_waiting_restarts_keep_order_under_pressure_and_recheck_permissions_on_resume() {
    let engine = cluster();
    for i in 0..4 {
        reserve(&engine, i).unwrap();
        loading(&engine, i);
        if i < 3 {
            engine.live()[i].state = State::Running;
        }
    }
    // Three maps are online, one is loading and the other eight have finished stopping.
    for i in 4..12 {
        lock(&engine.pending_restarts).push(i);
        engine.after_stop(i, &engine.server(i).unwrap(), After::QueueRestart, Local::now().date_naive(), None);
    }
    let (denied, result) = mpsc::channel();
    engine.register_restart_auth(
        "map-5",
        RestartAuth::new(
            "test",
            "operator",
            vec!["restart"],
            || Err("revoked".into()),
            Some(Arc::new(move |_| denied.send(()).unwrap())),
        ),
    );
    for available in [u64::MAX, 3 * GIB] {
        engine.start_available.store(available, Ordering::Relaxed);
        engine.pump_queue();
        assert_eq!(engine.queued(), 8, "unknown or low memory must prevent overlap");
        assert!(engine.start_wait_reason().is_some());
    }
    engine.cancel_waiting(4);
    let waiting = engine.waiting_snapshot(&engine.live());
    assert!(waiting[4].is_none());
    for (i, item) in waiting[5..].iter().enumerate() {
        assert_eq!(item.as_ref().unwrap().start_position, Some(i + 1));
    }
    engine.start_available.store(128 * GIB, Ordering::Relaxed);
    engine.config().max_parallel_starts = 1;
    engine.pump_queue();
    assert_eq!(engine.queued(), 7, "strict mode waits for the loading map");
    engine.config().max_parallel_starts = 3;
    engine.pump_queue();
    result
        .recv_timeout(Duration::from_secs(5))
        .expect("the first remaining restart was rechecked");
    assert_eq!(engine.queued(), 6);
    assert_eq!(engine.state_of(3), Some(State::Starting));
    assert!(engine.live()[4..].iter().all(|entry| entry.run_generation == 0));
    engine.cancel_queue();
    assert_eq!(engine.queued(), 0);
}
