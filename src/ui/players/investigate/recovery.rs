//! A confirmed local restore is a separate operation from the read-only investigation.
use super::*;
use crate::engine::{restore::RestoreHandle, Engine};
use std::time::Instant;

const STALE: &str = "Something changed since the check, so nothing was restored. Stop these servers and check again.";

#[derive(Default)]
pub(super) struct Recovery {
    selected: Option<CandidateVerificationKey>,
    opened: Option<Instant>,
    confirmed: bool,
    running: Option<RestoreHandle>,
    running_inputs: Option<InvestigationInputs>,
    /// What to say once the running restore is done.
    running_words: String,
}

impl Recovery {
    /// Shows the review for one tested backup. Nothing is confirmed by it.
    pub(super) fn open_review(&mut self, key: &CandidateVerificationKey) {
        self.selected = Some(key.clone());
        self.opened = Some(Instant::now());
        self.confirmed = false;
    }

    pub(super) fn reset_review(&mut self) {
        self.selected = None;
        self.opened = None;
        self.confirmed = false;
    }

    pub(super) fn review(
        &mut self,
        ui: &mut Ui,
        name: Option<&str>,
        request: &InvestigationRequest,
        report: &InvestigationReport,
        candidate: &BackupCandidate,
        verified: &backup::ArchiveStamp,
    ) -> bool {
        if let Err(why) = eligible(request, report, candidate, verified) {
            ui.colored_label(WARN, why);
            return false;
        }
        let key = key(candidate);
        if self.selected.as_ref() != Some(&key) {
            if primary(ui, "Review and restore").clicked() {
                self.open_review(&key);
            }
            return false;
        }
        let mut restore = false;
        ui.add_space(8.0);
        card_title(ui, "Restore one player");
        let who = name.map_or_else(|| format!("Player {}", report.eos_id), str::to_owned);
        ui.label(both_ways(ui, RichText::new(who).strong()));
        ui.strong(format!("{} ({})", candidate.server_name, map_name(&candidate.map)));
        ui.strong(backup_words(&when_text(candidate.timestamp), &candidate.elapsed_text));
        if let Some(at) = request.incident_time {
            ui.label(format!("Transfer at {}", moment_text(at)));
        }
        let replaces = report.live_profiles.iter().any(|f| f.kind == LiveProfileKind::ActiveArkProfile);
        for line in what_it_does(replaces) {
            ui.colored_label(WARN, line);
        }
        ui.label(OTHERS_STAY);
        crate::ui::theme::tick(ui, &mut self.confirmed, "I checked the player, the server and the backup time");
        ui.horizontal_wrapped(|ui| {
            if ui.button("Cancel").clicked() {
                self.reset_review();
            }
            restore = crate::ui::theme::danger_if(ui, self.confirmed, "Restore this player").clicked();
        });
        restore
    }
}

pub(in crate::ui) const OTHERS_STAY: &str = "Other players, tribes and transfers stay as they are.";

/// What a restore does to the player and to the last undo, in the same words on this PC and on a host.
pub(in crate::ui) fn what_it_does(replaces: bool) -> [&'static str; 2] {
    [
        if replaces {
            "The character this player has on this server now is replaced."
        } else {
            "This player has no character on this server now. The one in the backup is put back."
        },
        "You can undo this restore afterwards. An earlier restore on this server can't be undone any more.",
    ]
}

pub(super) fn backup_words(when: &str, age: &str) -> String {
    if age.is_empty() {
        format!("Backup from {when}")
    } else {
        format!("Backup from {when} ({age})")
    }
}

pub(super) fn key(c: &BackupCandidate) -> CandidateVerificationKey {
    CandidateVerificationKey {
        archive_path: c.archive_path.clone(),
        endpoint: c.endpoint.clone(),
        map: c.map.clone(),
    }
}

fn eligible(
    request: &InvestigationRequest,
    report: &InvestigationReport,
    c: &BackupCandidate,
    stamp: &backup::ArchiveStamp,
) -> Result<(), &'static str> {
    if report.remote_host.is_some()
        || report.readiness.is_blocked()
        || report.timed_out
        || report.truncated
        || report.cancelled
        || request.eos_id != report.eos_id
        || !valid_id(&request.eos_id)
        || c.source != CandidateSource::WorldBackup
        || c.archive_stamp.as_ref() != Some(stamp)
        || c.profile_crc32.is_none()
        || !c.entry_name.eq_ignore_ascii_case(&format!("{}.arkprofile", report.eos_id))
    {
        return Err("Check again and test this backup before you restore from it.");
    }
    if request.profiles.iter().any(|p| p.live_state != State::Stopped) {
        return Err("Stop every server in this check and check again.");
    }
    if report.live_profiles.iter().any(|f| f.local_revision.is_none()) {
        return Err("The file this player has now couldn't be read. Make sure the Hub can open it and check again.");
    }
    if report.live_profiles.iter().any(|f| {
        f.kind == LiveProfileKind::ActiveArkProfile
            && (f.endpoints.as_slice() != [c.endpoint.as_str()] || f.path.file_name() != Some(c.entry_name.as_ref()))
    }) {
        return Err(
            "This player also has a character on another server, or under another file name. Sort that out first, then check again.",
        );
    }
    Ok(())
}

struct Review {
    request: InvestigationRequest,
    candidate: BackupCandidate,
    live: Vec<LiveProfileFinding>,
    all: bool,
    started: Instant,
}

impl Review {
    // The engine owns the Busy states for the duration of this reservation. Read
    // current configuration, but never pass our own Busy marker to the scanner.
    fn check_maps(&self, engine: &Engine) -> Result<(), String> {
        let config = engine.config();
        let live = engine.live();
        let old = &self.request.profiles;
        if live.len() != config.servers.len() || backup_claims(&config.servers, &live) != self.request.backup_claims {
            return Err(STALE.into());
        }
        let current = config
            .servers
            .iter()
            .zip(live.iter())
            .map(|(s, l)| ProfileTarget::capture(s, Some(l), &self.request.eos_id))
            .collect::<Vec<_>>();
        drop(live);
        drop(config);
        let shared = |a: &Option<PathBuf>, b: &Option<PathBuf>| a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| same_folder(a, b));
        let mut found = 0;
        for now in current {
            let Some(p) = old.iter().find(|p| p.endpoint == now.endpoint) else {
                if self.all {
                    return Err(STALE.into());
                }
                if old.iter().any(|p| {
                    (!now.cluster_id.trim().is_empty() && p.cluster_id.trim().eq_ignore_ascii_case(now.cluster_id.trim()))
                        || shared(&p.active_saves, &now.active_saves)
                        || shared(&p.active_cluster_dir, &now.active_cluster_dir)
                }) {
                    return Err("Other servers share this cluster or its folders. Check all servers before you restore.".into());
                }
                continue;
            };
            if now.live_state != State::Busy
                || p.name != now.name
                || p.map != now.map
                || p.install != now.install
                || p.active_saves != now.active_saves
                || p.active_backups != now.active_backups
                || p.backup_base != now.backup_base
                || p.cluster_id != now.cluster_id
                || p.active_cluster_dir != now.active_cluster_dir
                || now.invalid_cluster_id
                || now.run_resolution_error.is_some()
                || now.online_now
            {
                return Err(STALE.into());
            }
            found += 1;
        }
        if found != old.len() || self.started.elapsed() > Duration::from_secs(300) {
            return Err(STALE.into());
        }
        Ok(())
    }

    fn execute(self, engine: &Arc<Engine>) -> Result<String, String> {
        let c = &self.candidate;
        let stamp = c.archive_stamp.as_ref().ok_or(STALE)?;
        let affected = self.request.profiles.iter().map(|p| p.endpoint.as_str()).collect::<Vec<_>>();
        let held = engine.reserve_survivor_restore(
            &c.endpoint,
            &c.entry_name,
            &affected,
            crate::engine::restore::RecoveryAccess::Direct,
        )?;
        self.check_maps(engine)?;
        let profile = self.request.profiles.iter().find(|p| p.endpoint == c.endpoint).ok_or(STALE)?;
        if held.targets.map != c.map
            || held.targets.owner != c.endpoint
            || Some(&held.targets.saves) != profile.active_saves.as_ref()
            || c.archive_path.parent() != profile.active_backups.as_deref()
        {
            return Err(STALE.into());
        }
        if !matches!(
            open_scan_dir(c.archive_path.parent().ok_or(STALE)?, profile.backup_base.as_deref()),
            ScanDir::Readable(_)
        ) {
            return Err(STALE.into());
        }
        let file = stamp.reopen(&c.archive_path).map_err(|_| STALE)?;
        let crc = u32::from_str_radix(c.profile_crc32.as_deref().ok_or(STALE)?, 16).map_err(|_| STALE)?;
        // Re-read the live evidence last. The fully tested archive is pinned above,
        // so this pass does not enumerate hundreds of unrelated archives.
        let mut live_only = self.request.clone();
        for p in &mut live_only.profiles {
            p.active_backups = None;
        }
        let mut current = run_investigation(&live_only, &AtomicBool::new(false), |_, _, _| {});
        current.candidates.push(c.clone());
        if current.live_profiles != self.live || !current.issues.is_empty() || assess_readiness(&current, &live_only).is_blocked() {
            return Err(STALE.into());
        }
        self.check_maps(engine)?;
        backup::restore_survivor(
            file,
            &held.targets,
            &c.entry_name,
            c.entry_size,
            crc,
            engine.survivor_map_keys(&affected)?,
        )
        .map_err(|e| format!("The restore stopped. {e}"))?;
        Ok(format!(
            "The player was restored on {}. Look for them in game. Undo works while the cluster is stopped, until they play again.",
            c.server_name
        ))
    }
}

/// What this screen says after a restore.
pub(super) fn restored_words(name: Option<&str>, server: &str, when: &str) -> String {
    format!(
        "{} was restored on {server} from {when}. Start the server and check in game. You can undo this under Backups, Undo last restore.",
        name.unwrap_or("The player")
    )
}

impl InvestigationState {
    pub(in crate::ui::players) fn confirm_recovery(&mut self, engine: &Arc<Engine>) -> Result<Arc<AtomicBool>, String> {
        if !self.recovery.confirmed
            || self.recovery.running.is_some()
            || self.pending.is_some()
            || self.verification.is_some()
            || self.report_inputs.as_ref() != Some(&self.current_inputs())
        {
            return Err(STALE.into());
        }
        let selected = self.recovery.selected.as_ref().ok_or(STALE)?;
        let request = self.scanned.as_ref().ok_or(STALE)?;
        let report = self.report.as_ref().ok_or(STALE)?;
        let c = report.candidates.iter().find(|c| key(c) == *selected).ok_or(STALE)?;
        let Some(CandidateVerificationOutcome::Verified(_, Some(stamp))) = self.verification_outcomes.get(selected) else {
            return Err(STALE.into());
        };
        eligible(request, report, c, stamp)?;
        let anchor = request
            .source_endpoint
            .as_ref()
            .or(request.destination_endpoint.as_ref())
            .or(self.sidebar.as_ref());
        let started = self.scan_started.ok_or(STALE)?.min(self.recovery.opened.ok_or(STALE)?);
        if started.elapsed() > Duration::from_secs(300) {
            return Err(STALE.into());
        }
        let review = Review {
            request: request.clone(),
            candidate: c.clone(),
            live: report.live_profiles.clone(),
            all: self.scope == InvestigationScope::AllLocalServers
                || !request
                    .profiles
                    .iter()
                    .any(|p| Some(&p.endpoint) == anchor && !p.cluster_id.trim().is_empty()),
            started,
        };
        // Worded before the report goes, as only that may know the name.
        let words = restored_words(self.name().as_deref(), &c.server_name, &when_text(c.timestamp));
        engine.refuse_on_client_copy()?;
        let handle = engine.start_restore_task(&c.endpoint, move |engine, _| review.execute(engine))?;
        let done = handle.done.clone();
        self.recovery.running_inputs = Some(self.current_inputs());
        self.recovery.running_words = words;
        self.invalidate_report();
        self.recovery.running = Some(handle);
        Ok(done)
    }

    pub(super) fn recovery_status(&mut self, ui: &mut Ui) -> Option<Option<InvestigationAction>> {
        let job = self.recovery.running.as_ref()?;
        if let Some(result) = job.try_result() {
            self.recovery.running = None;
            let same = self.recovery.running_inputs.take().as_ref() == Some(&self.current_inputs());
            return Some(match result {
                Ok(_) => same.then(|| {
                    self.restored = Some(std::mem::take(&mut self.recovery.running_words));
                    InvestigationAction::RunScan
                }),
                // The engine has told it already. On this page it belongs beside the player it was for.
                Err(why) => {
                    if same {
                        self.input_error = Some(why);
                    }
                    None
                }
            });
        }
        busy_line(ui, "Restoring the player…");
        ui.ctx().request_repaint_after(Duration::from_millis(200));
        Some(None)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{make_server, write_zip, EOS_ID, OTHER_ID};
    use super::*;
    use crate::{config::Config, paths::own_dir};

    fn fixture(root: &Path) -> (Arc<Engine>, InvestigationRequest, InvestigationReport) {
        fixture_with_worlds(root, None)
    }

    fn fixture_with_worlds(root: &Path, worlds: Option<&Path>) -> (Arc<Engine>, InvestigationRequest, InvestigationReport) {
        let island = make_server(root, "island", "Island", "TheIsland_WP", "alpha");
        let beta = if worlds.is_some() {
            make_server(root, "beta", "Dragontopia", "Dragontopia_WP", "alpha")
        } else {
            make_server(root, "beta", "Ragnarok", "Ragnarok_WP", "alpha")
        };
        fs::create_dir_all(island.saves_dir()).unwrap();
        fs::create_dir_all(beta.saves_dir()).unwrap();
        fs::create_dir_all(root.join("cluster-shared/clusters/alpha")).unwrap();
        let profile = format!("{EOS_ID}.arkprofile");
        let other = format!("{OTHER_ID}.arkprofile");
        fs::write(island.saves_dir().join(&profile), b"live").unwrap();
        fs::write(island.saves_dir().join(format!("{EOS_ID}.profilebak")), b"current spare").unwrap();
        fs::write(island.saves_dir().join(&other), b"untouched").unwrap();
        fs::write(island.saves_dir().join("123.arktribe"), b"untouched").unwrap();
        fs::write(beta.saves_dir().join(&other), b"sibling").unwrap();
        if let Some(storage) = worlds {
            // Never write test profiles or tribes into a bootable server's save tree.
            for (server, slot) in [(&island, "B4Island"), (&beta, "B4Dragon")] {
                let name = format!("{}.ark", server.map);
                let source = storage.join(slot).join(&server.map).join(&name);
                assert!(fs::copy(source, server.saves_dir().join(name)).unwrap() > 0);
            }
            fs::write(island.saves_dir().join(&profile), b"rescued").unwrap();
            let what = crate::backup::Contents {
                before_update: None,
                map: island.map.clone(),
                advanced: true,
                profiles: true,
                cluster: None,
                settings: vec![],
                mods: vec![],
                save_games: None,
                server: None,
            };
            let made =
                crate::backup::create_made_owned(&island.saves_dir(), &island.backups_dir(), true, &what, false, &island.endpoint).unwrap();
            assert!(made.failed.is_empty() && made.links.is_empty());
            fs::write(island.saves_dir().join(&profile), b"live").unwrap();
        } else {
            write_zip(
                &island.backups_dir().join("TheIsland_WP_24.11.2026_14.00.00.zip"),
                Some("island"),
                &[
                    ("TheIsland_WP.ark", b"world"),
                    (&profile, b"rescued"),
                    (&format!("{EOS_ID}.profilebak"), b"old spare"),
                    (&other, b"other"),
                    ("123.arktribe", b"old"),
                ],
            );
        }
        let profiles = [&island, &beta].map(|s| ProfileTarget::capture(s, None, EOS_ID)).to_vec();
        let engine = Engine::new(
            Config {
                servers: vec![island, beta],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: vec![],
            source_endpoint: Some("island".into()),
            destination_endpoint: Some("beta".into()),
            incident_time: None,
            profiles,
            backup_claims: backup_claims(&engine.config().servers, &engine.live()),
            requested_at: Local::now(),
        };
        let report = run_investigation(&request, &AtomicBool::new(false), |_, _, _| {});
        assert!(!report.readiness.is_blocked(), "{:?}", report.readiness.blockers);
        assert_eq!(report.candidates.len(), 1);
        (engine, request, report)
    }

    #[test]
    fn verified_confirmed_recovery_and_undo_touch_only_the_selected_survivor() {
        round_trip(None);
    }

    #[test]
    #[ignore = "requires two stopped ASA world copies under HUB_DRILL_CLUSTER"]
    fn stopped_worlds_survivor_recovery_drill() {
        let storage = std::env::var_os("HUB_DRILL_CLUSTER").unwrap_or_else(|| "target/b4-dragon/B4Storage".into());
        round_trip(Some(Path::new(&storage)));
    }

    fn round_trip(worlds: Option<&Path>) {
        let root = own_dir("guided-undo");
        let (engine, request, report) = fixture_with_worlds(&root, worlds);
        let c = &report.candidates[0];
        let selected = key(c);
        let saves = engine.config().servers[0].saves_dir();
        let live = saves.join(&c.entry_name);
        let check_others = || {
            assert_eq!(fs::read(saves.join(format!("{EOS_ID}.profilebak"))).unwrap(), b"current spare");
            let other = format!("{OTHER_ID}.arkprofile");
            assert_eq!(fs::read(saves.join(&other)).unwrap(), b"untouched");
            assert_eq!(fs::read(saves.join("123.arktribe")).unwrap(), b"untouched");
            assert_eq!(fs::read(engine.config().servers[1].saves_dir().join(&other)).unwrap(), b"sibling");
            if let Some(storage) = worlds {
                let servers = engine.config().servers.clone();
                for (server, slot) in servers.iter().zip(["B4Island", "B4Dragon"]) {
                    let name = format!("{}.ark", server.map);
                    let source = storage.join(slot).join(&server.map).join(&name);
                    assert!(
                        fs::read(source).unwrap() == fs::read(server.saves_dir().join(name)).unwrap(),
                        "{slot} changed"
                    );
                }
            } else {
                assert!(!saves.join("TheIsland_WP.ark").exists());
            }
        };
        let mut state = InvestigationState::default();
        state.eos_id_input = EOS_ID.into();
        state.source_endpoint = request.source_endpoint.clone();
        state.destination_endpoint = request.destination_endpoint.clone();
        state.report_inputs = Some(state.current_inputs());
        state.report = Some(report);
        state.scanned = Some(request);
        state.scan_started = Some(Instant::now());
        state.recovery.selected = Some(selected.clone());
        state.recovery.confirmed = true;
        state.recovery.opened = Some(Instant::now());
        assert!(state.confirm_recovery(&engine).is_err(), "verification required");
        state.start_candidate_verification(selected.archive_path.clone(), selected.endpoint.clone(), selected.map.clone());
        let deadline = Instant::now() + Duration::from_secs(if worlds.is_some() { 120 } else { 15 });
        while state.verification.is_some() && Instant::now() < deadline {
            state.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(
                state.verification_outcomes.get(&selected),
                Some(CandidateVerificationOutcome::Verified(_, Some(_)))
            ),
            "{:?}",
            state.verification_outcomes.get(&selected)
        );
        state.recovery.selected = Some(selected);
        state.recovery.opened = Some(Instant::now());
        assert!(state.confirm_recovery(&engine).is_err(), "approval required");
        assert_eq!(fs::read(&live).unwrap(), b"live");
        state.recovery.confirmed = true;
        state.scan_started = Some(Instant::now() - Duration::from_secs(301));
        assert!(state.confirm_recovery(&engine).is_err(), "reopening cannot extend the scan");
        state.scan_started = Some(Instant::now());
        state.confirm_recovery(&engine).unwrap();
        state.recovery.running.take().unwrap().wait().unwrap();
        assert!(state.report.is_none());
        assert_eq!(fs::read(&live).unwrap(), b"rescued");
        check_others();
        let transfer = root.join("cluster-shared/clusters/alpha").join(EOS_ID);
        fs::write(&transfer, b"in transit").unwrap();
        assert!(engine.start_undo_restore("island").unwrap().wait().is_err());
        assert_eq!(fs::read(&live).unwrap(), b"rescued");
        assert_eq!(fs::read(&transfer).unwrap(), b"in transit");
        fs::remove_file(&transfer).unwrap();
        fs::write(&live, b"changed").unwrap();
        assert!(engine.start_undo_restore("island").unwrap().wait().is_err());
        assert_eq!(fs::read(&live).unwrap(), b"changed");
        fs::write(&live, b"rescued").unwrap();
        engine.start_undo_restore("island").unwrap().wait().unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"live");
        check_others();
    }

    #[test]
    fn a_refused_restore_is_told_only_beside_its_own_player() {
        let root = own_dir("guided-refused");
        let (engine, ..) = fixture(&root);
        let ctx = eframe::egui::Context::default();
        for (next, told) in [(OTHER_ID, None), (EOS_ID, Some("refused"))] {
            let mut state = InvestigationState::default();
            state.prefill(EOS_ID.into(), Vec::new(), None, None);
            state.recovery.running_inputs = Some(state.current_inputs());
            state.recovery.running = Some(engine.start_restore_task("island", |_, _| Err("refused".into())).unwrap());
            // Someone else is opened while it runs.
            state.prefill(next.into(), Vec::new(), None, None);
            let deadline = Instant::now() + Duration::from_secs(60);
            while state.recovery.running.is_some() {
                assert!(Instant::now() < deadline);
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    state.recovery_status(ui);
                });
                output.textures_delta.clear();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(state.input_error.as_deref(), told);
        }
    }

    #[test]
    fn nothing_in_the_way_may_be_passed_over() {
        let root = own_dir("guided-blocked");
        let (_, request, mut report) = fixture(&root);
        let candidate = report.candidates[0].clone();
        let stamp = candidate.archive_stamp.clone().unwrap();
        eligible(&request, &report, &candidate, &stamp).unwrap();
        report.readiness.blockers.push(RecoveryBlocker {
            title: "In the way".into(),
            detail: String::new(),
        });
        assert!(eligible(&request, &report, &candidate, &stamp).is_err());
    }

    #[test]
    fn unscanned_maps_cannot_share_a_recovery_folder_or_cluster() {
        let root = own_dir("guided-shared");
        let (engine, mut request, report) = fixture(&root);
        request.profiles.truncate(1);
        request.destination_endpoint = None;
        engine.live()[0].state = State::Busy;
        let mut review = Review {
            request,
            candidate: report.candidates[0].clone(),
            live: report.live_profiles,
            all: false,
            started: Instant::now(),
        };
        engine.config().servers[1].cluster_id = "ALPHA".into();
        assert!(review.check_maps(&engine).is_err());
        engine.config().servers[1].cluster_id = "other".into();
        review.check_maps(&engine).unwrap();
        {
            let mut config = engine.config();
            config.servers[1].map = config.servers[0].map.clone();
            config.servers[1].folder = config.servers[0].folder.clone();
            review.request.backup_claims = backup_claims(&config.servers, &engine.live());
        }
        assert!(review.check_maps(&engine).unwrap_err().contains("Check all servers"));
    }

    #[test]
    fn create_then_undo_removes_only_the_new_profile() {
        let root = own_dir("guided-create");
        let (engine, request, _) = fixture(&root);
        let saves = engine.config().servers[0].saves_dir();
        let live = saves.join(format!("{EOS_ID}.arkprofile"));
        fs::remove_file(&live).unwrap();
        let report = run_investigation(&request, &AtomicBool::new(false), |_, _, _| {});
        Review {
            request,
            candidate: report.candidates[0].clone(),
            live: report.live_profiles,
            all: true,
            started: Instant::now(),
        }
        .execute(&engine)
        .unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"rescued");
        engine.start_undo_restore("island").unwrap().wait().unwrap();
        assert!(!live.exists());
        assert_eq!(fs::read(saves.join(format!("{EOS_ID}.profilebak"))).unwrap(), b"current spare");
    }

    #[test]
    fn new_transfer_journal_active_sibling_changed_profile_and_replaced_archive_stop_commit() {
        let root = own_dir("guided-stale");
        let (engine, request, report) = fixture(&root);
        let c = &report.candidates[0];
        let saves = engine.config().servers[0].saves_dir();
        let live = saves.join(&c.entry_name);
        let review = || Review {
            request: request.clone(),
            candidate: c.clone(),
            live: report.live_profiles.clone(),
            all: true,
            started: Instant::now(),
        };
        engine.live()[1].state = State::Running;
        assert!(review().execute(&engine).is_err());
        engine.live()[1].state = State::Stopped;
        let sibling = engine.config().servers[1].saves_dir().join(&c.entry_name);
        for path in [
            root.join("cluster-shared/clusters/alpha").join(EOS_ID),
            saves.join("TheIsland_WP.ark-journal"),
            sibling,
        ] {
            fs::write(&path, b"new evidence").unwrap();
            assert_eq!(review().execute(&engine).unwrap_err(), STALE);
            assert_eq!(fs::read(&path).unwrap(), b"new evidence");
            fs::remove_file(path).unwrap();
        }
        assert_eq!(fs::read(&live).unwrap(), b"live");
        let mut expired = review();
        expired.started -= Duration::from_secs(301);
        assert_eq!(expired.execute(&engine).unwrap_err(), STALE);
        let modified = live.metadata().unwrap().modified().unwrap();
        fs::rename(&live, root.join("previous.arkprofile")).unwrap();
        fs::write(&live, b"swap").unwrap();
        fs::File::options().write(true).open(&live).unwrap().set_modified(modified).unwrap();
        assert_eq!(review().execute(&engine).unwrap_err(), STALE);
        let mut fresh = review();
        fresh.live = run_investigation(&request, &AtomicBool::new(false), |_, _, _| {}).live_profiles;
        let old = root.join("old.zip");
        fs::rename(&c.archive_path, &old).unwrap();
        fs::copy(old, &c.archive_path).unwrap();
        assert_eq!(fresh.execute(&engine).unwrap_err(), STALE);
        assert_eq!(fs::read(&live).unwrap(), b"swap");
        assert!(engine.live().iter().all(|l| l.state == State::Stopped));
    }
}
