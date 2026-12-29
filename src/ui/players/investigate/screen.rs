//! The screen for one player: what to check, what the check found, and the backups that can bring them back.
use super::*;
use crate::ui::theme::{icon, icon_button, semibold, spoken, styled, Look};

/// Restoring needs all of them stopped, also those the check itself has nothing against.
const STOP_ALL: &str = "Stop every server in this check, then check again before restoring a player.";

/// "Bobbie (Rex)", as the search shows the same player.
fn player_name<'a>(names: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut names = names.map(|name| name.trim()).filter(|name| !name.is_empty());
    let first = names.next()?;
    let rest = names.collect::<Vec<_>>().join(", ");
    Some(if rest.is_empty() {
        first.to_owned()
    } else {
        format!("{first} ({rest})")
    })
}

fn small(ui: &mut Ui, text: impl Into<String>, colour: egui::Color32) {
    ui.label(both_ways(ui, RichText::new(text).size(scale::SMALL).color(colour)));
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// The backup and the player's file in it, by name.
fn file_line(c: &BackupCandidate) -> String {
    let checksum = c.profile_crc32.as_ref().map_or_else(String::new, |crc| format!(", checksum {crc}"));
    format!(
        "{} ({}) holds {} ({} bytes{checksum})",
        file_name(&c.archive_path),
        format_size(c.archive_size),
        c.entry_name,
        c.entry_size
    )
}

/// How many places or files the check could not read. A file can be counted and listed, so the larger number is taken.
fn unreadable(report: &InvestigationReport) -> usize {
    let listed = report.issues.iter().filter(|issue| issue.kind.hides_evidence()).count();
    listed.max(report.unreadable_archives)
}

/// A finished check, and what decides whether it can still be acted on.
struct Found<'a> {
    report: &'a InvestigationReport,
    /// Why the check has to run again before anything is restored.
    recheck: Option<&'static str>,
    ctx: &'a InvestigationUiContext<'a>,
}

impl InvestigationState {
    /// The player's name as far as it is known: from the page that opened this, or from what the check read.
    pub(in crate::ui::players) fn name(&self) -> Option<String> {
        player_name(self.known_names.iter()).or_else(|| {
            let report = self.report.as_ref()?;
            player_name(report.account_names.iter().chain(&report.survivor_names))
        })
    }

    /// Draws the check of one player on this PC.
    pub(in crate::ui::players) fn show(
        &mut self,
        ui: &mut Ui,
        profiles: &[(String, String, String)], // (endpoint, server_name, map)
    ) -> Option<InvestigationAction> {
        self.show_with_context(ui, profiles, &InvestigationUiContext::default())
    }

    /// Draws the check of one player for either this PC or a connected host.
    pub(in crate::ui::players) fn show_with_context(
        &mut self,
        ui: &mut Ui,
        profiles: &[(String, String, String)], // (endpoint, server_name, map)
        ctx: &InvestigationUiContext<'_>,
    ) -> Option<InvestigationAction> {
        let is_remote = ctx.remote_host.is_some();
        if !is_remote {
            let frame = ui.ctx().cumulative_frame_nr();
            if self.last_frame.replace(frame).is_some_and(|prior| frame.saturating_sub(prior) > 1) {
                self.recovery.reset_review();
            }
            if let Some(action) = self.recovery_status(ui) {
                return action;
            }
            self.poll();
            if self.verification.is_some() {
                ui.ctx().request_repaint_after(no_faster(Duration::from_millis(250)));
            }
        } else if ctx.remote_busy.is_some() {
            // A remote check is in flight: never show a prior report alongside it.
            self.report = None;
            self.cancel_verification();
            self.verification_outcomes.clear();
            if self.report_inputs.is_none() {
                self.report_inputs = Some(self.current_inputs());
            }
        } else if ctx.remote_error.is_some() {
            // A failed or timed-out remote check must not leave a prior report on screen.
            self.invalidate_report();
        }

        // Anchor inputs for a report delivered externally (e.g. remote Done) when its EOS ID matches;
        // otherwise discard any mismatched report.
        if self.report_inputs.is_none() {
            if let Some(eos_matches) = self
                .report
                .as_ref()
                .map(|report| report.eos_id.eq_ignore_ascii_case(self.eos_id_input.trim()))
            {
                if eos_matches {
                    self.report_inputs = Some(self.current_inputs());
                } else {
                    self.invalidate_report();
                }
            }
        }

        let layer = ui.layer_id();
        // Keep source/destination selections valid if a profile was removed.
        if let Some(ep) = &self.source_endpoint {
            if !profiles.iter().any(|(p, _, _)| p == ep) {
                self.source_endpoint = None;
            }
        }
        if let Some(ep) = &self.destination_endpoint {
            if !profiles.iter().any(|(p, _, _)| p == ep) {
                self.destination_endpoint = None;
            }
        }

        let mut action = None;
        if self.invalidate_if_inputs_changed() && is_remote && ctx.remote_busy.is_some() {
            action = Some(InvestigationAction::CancelScan);
        }

        // Every player starts at the top, with the sections as that player needs them.
        egui::ScrollArea::vertical()
            .id_salt(("survivor-investigation", self.visit))
            .auto_shrink(false)
            .show(ui, |ui| {
                let back = icon_button(ui, icon::CHEVRON_LEFT, "Find a player", Look::Plain);
                let back = spoken(back, "Back to Find a player");
                if back.clicked() {
                    action = Some(InvestigationAction::Back);
                }
                ui.add_space(4.0);
                if let Some(done) = &self.restored {
                    banner(ui, GOOD, done, None);
                    ui.add_space(4.0);
                }
                let first = self.what_to_check(ui, profiles, ctx, &mut action);
                // Whoever came by keyboard goes on from here. Never from under a pop-up.
                if self.focus && ui.memory(|m| m.allows_interaction(layer)) {
                    self.focus = false;
                    ui.memory_mut(|m| m.request_focus(first.unwrap_or(back.id)));
                }

                let Some(report) = self.report.clone() else { return };
                let recheck = if is_remote {
                    None
                } else if self.scan_started.is_some_and(|at| at.elapsed() > Duration::from_secs(300)) {
                    Some("This check is over five minutes old. Check again before restoring a player.")
                } else if self
                    .scanned
                    .as_ref()
                    .is_some_and(|r| r.profiles.iter().any(|p| p.live_state != State::Stopped))
                {
                    Some(STOP_ALL)
                } else {
                    None
                };
                if recheck.is_some() {
                    self.recovery.reset_review();
                }
                ui.add_space(4.0);
                ui.scope(|ui| {
                    if ctx.offline {
                        // What was last found can still be read, but nothing can be asked of the host.
                        ui.disable();
                    }
                    let found = Found {
                        report: &report,
                        recheck,
                        ctx,
                    };
                    self.result(ui, &found);
                    ui.add_space(4.0);
                    self.backups(ui, &found, &mut action);
                    ui.add_space(4.0);
                    self.what_was_checked(ui, &report);
                });
            });

        action
    }

    /// Who is checked, what is known of the way they went, and the button that starts it. Returns what to do first.
    fn what_to_check(
        &mut self,
        ui: &mut Ui,
        profiles: &[(String, String, String)],
        ctx: &InvestigationUiContext<'_>,
        action: &mut Option<InvestigationAction>,
    ) -> Option<egui::Id> {
        let is_remote = ctx.remote_host.is_some();
        let mut first = None;
        card(ui, |ui| {
            card_title(ui, &format!("Check and restore {}", self.name().as_deref().unwrap_or("a player")));
            ui.horizontal_wrapped(|ui| {
                if self.given {
                    ui.label(RichText::new(format!("ID {}", self.eos_id_input)).monospace().color(MUTED));
                } else {
                    let label = ui.label("Player ID");
                    let edit = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.eos_id_input)
                                .hint_text("Paste the 32-character account ID")
                                .desired_width(ui.available_width().min(398.0)),
                        )
                        .labelled_by(label.id);
                    if edit.changed() {
                        self.input_error = None;
                    }
                    first = Some(edit.id);
                }
                if let Some(host) = ctx.remote_host {
                    ui.colored_label(MUTED, format!("On {host}"));
                }
            });
            let typed = self.eos_id_input.trim();
            if !self.given && typed.is_empty() {
                ui.colored_label(MUTED, "Don't have the ID? Go back and find the player by name.");
            } else if !typed.is_empty() && !valid_id(typed) {
                small(ui, ID_HELP, BAD);
            }
            ui.colored_label(
                MUTED,
                "Looks through saves, cluster transfers and backups. Checking changes no files.",
            );
            if let (Some(why), false) = (ctx.capability_refusal, ctx.offline) {
                banner(ui, MUTED, why, None);
            }

            self.transfer_details(ui, profiles, is_remote);
            if self.invalidate_if_inputs_changed() && is_remote && ctx.remote_busy.is_some() {
                *action = Some(InvestigationAction::CancelScan);
            }

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let busy = if is_remote {
                    ctx.remote_busy.is_some()
                } else {
                    self.pending.is_some()
                };
                if !busy {
                    let id_ok = valid_id(self.eos_id_input.trim());
                    let disabled_why = if let Some(why) = ctx.capability_refusal {
                        why
                    } else if profiles.is_empty() {
                        if is_remote {
                            "No servers are listed on this host"
                        } else {
                            "Add a local server first"
                        }
                    } else {
                        ID_HELP
                    };
                    // Once nothing is in the way, the next step is a backup below.
                    let ready = self.report.as_ref().is_some_and(|report| !report.readiness.is_blocked());
                    let label = if self.report.is_some() { "Check again" } else { "Check now" };
                    let look = if ready { Look::Plain } else { Look::Primary };
                    let can_run = id_ok && !profiles.is_empty() && ctx.capability_refusal.is_none();
                    let run = ui.add_enabled(can_run, styled(label, look));
                    if can_run {
                        first = Some(run.id);
                    }
                    if run.on_disabled_hover_text(disabled_why).clicked() {
                        self.restored = None;
                        self.begin_host_scan();
                        *action = Some(InvestigationAction::RunScan);
                    }
                } else {
                    if primary(ui, "Cancel").clicked() {
                        self.invalidate_report();
                        if is_remote {
                            *action = Some(InvestigationAction::CancelScan);
                        } else {
                            self.cancel_in_flight();
                        }
                    }
                    if let Some(status) = ctx.remote_busy {
                        busy_line(ui, RichText::new(status).color(MUTED));
                    } else if let Some(job) = &self.pending {
                        let status = if job.total > 0 {
                            format!("{} ({} of {})", job.phase, job.done.min(job.total), job.total)
                        } else {
                            job.phase.clone()
                        };
                        busy_line(ui, RichText::new(status).color(MUTED));
                    }
                }
            });
            if let Some(err) = &self.input_error {
                banner(ui, BAD, err, None);
            }
            if let Some(err) = ctx.remote_error {
                banner(ui, BAD, err, None);
            }
        });
        first
    }

    /// Whether the two servers are only where this player was seen or opened from, as nobody has changed them.
    fn only_filled_in(&self) -> bool {
        let kept = |now: &Option<String>, given: &Option<String>| now.is_none() || now == given;
        kept(&self.source_endpoint, &self.filled_in.0) && kept(&self.destination_endpoint, &self.filled_in.1)
    }

    fn transfer_details(&mut self, ui: &mut Ui, profiles: &[(String, String, String)], is_remote: bool) {
        let server = |chosen: &Option<String>| {
            let (_, name, map) = profiles.iter().find(|(endpoint, _, _)| Some(endpoint) == chosen.as_ref())?;
            Some(format!("{name} ({})", map_name(map)))
        };
        // The maps can come from the search. Only what a person filled in opens the section by itself.
        let filled = !self.incident_time_input.trim().is_empty() || self.scope != InvestigationScope::default();
        let shown = egui::CollapsingHeader::new("Transfer details")
            .id_salt(("transfer-details", self.visit))
            .default_open(filled)
            .show(ui, |ui| {
                ui.colored_label(MUTED, "Optional. Fill these in if the player vanished while moving between maps.");
                if self.only_filled_in() && self.source_endpoint.is_some() {
                    let help = if self.seen_there {
                        "Filled in with where the player was seen. Change it if that isn't the way they went."
                    } else {
                        "Filled in with the server you came from. Change it if that isn't the way they went."
                    };
                    ui.colored_label(MUTED, help);
                }
                let gap = ui.spacing().item_spacing.x;
                // Text boxes side by side don't wrap by themselves.
                let (width, row) = if ui.available_width() >= 550.0 {
                    let half = (ui.available_width() - gap) / 2.0 - 1.0;
                    (half, egui::Layout::left_to_right(egui::Align::TOP))
                } else {
                    (ui.available_width(), egui::Layout::top_down(egui::Align::LEFT))
                };
                ui.with_layout(row, |ui| {
                    for (id, title, choice) in [
                        ("o10-source-map", "Came from", &mut self.source_endpoint),
                        ("o10-dest-map", "Went to", &mut self.destination_endpoint),
                    ] {
                        ui.vertical(|ui| {
                            ui.set_width(width);
                            let label = ui.label(title);
                            egui::ComboBox::from_id_salt(id)
                                .width(width)
                                .truncate()
                                .selected_text(server(choice).unwrap_or_else(|| "Any server".into()))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(choice, None, "Any server");
                                    for (ep, name, map) in profiles {
                                        ui.selectable_value(choice, Some(ep.clone()), format!("{name} ({})", map_name(map)));
                                    }
                                })
                                .response
                                .labelled_by(label.id);
                        });
                    }
                });
                ui.with_layout(row, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        let label = ui.label("Transfer time (optional, local time)");
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.incident_time_input)
                                .hint_text("YYYY-MM-DD HH:MM")
                                .desired_width(f32::INFINITY),
                        );
                        if edit.labelled_by(label.id).changed() {
                            self.input_error = None;
                        }
                    });
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        let label = ui.label("Search");
                        egui::ComboBox::from_id_salt("o10-scope")
                            .width(width)
                            .truncate()
                            .selected_text(self.scope.label(is_remote))
                            .show_ui(ui, |ui| {
                                for choice in [InvestigationScope::ClusterOrAll, InvestigationScope::AllLocalServers] {
                                    ui.selectable_value(&mut self.scope, choice, choice.label(is_remote));
                                }
                            })
                            .response
                            .labelled_by(label.id);
                    });
                });
            });
        if shown.fully_closed() {
            // These decide which cluster is checked, so they are never set out of sight.
            let (from_words, to_words) = match (self.only_filled_in(), self.seen_there) {
                (true, true) => ("Last seen on", "Also seen on"),
                (true, false) => ("Opened from", "Went to"),
                (false, _) => ("Came from", "Went to"),
            };
            let mut set = Vec::new();
            if let Some(from) = server(&self.source_endpoint) {
                set.push(format!("{from_words} {from}."));
            }
            if let Some(to) = server(&self.destination_endpoint) {
                set.push(format!("{to_words} {to}."));
            }
            if !set.is_empty() {
                small(ui, set.join(" "), MUTED);
            }
        }
    }

    /// Whether this player can be restored, and everything that is in the way.
    fn result(&mut self, ui: &mut Ui, found: &Found<'_>) {
        let Found { report, recheck, .. } = *found;
        let blocked = report.readiness.is_blocked();
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let title = RichText::new("Result").family(semibold()).size(scale::LEAD);
                let heading = ui.add(egui::Label::new(title).sense(egui::Sense::focusable_noninteractive()));
                // Once for each check, and never from under a pop-up.
                if self.announced != Some(report.scanned_at) && ui.memory(|m| m.allows_interaction(ui.layer_id())) {
                    self.announced = Some(report.scanned_at);
                    heading.request_focus();
                    // After a restore, how that went is at the top and must stay in sight.
                    if self.restored.is_none() {
                        heading.scroll_to_me(Some(egui::Align::TOP));
                    }
                }
                if blocked {
                    pill(ui, "Not ready to restore", WARN);
                } else if recheck.is_some() {
                    pill(ui, "Check again first", WARN);
                } else {
                    pill(ui, "Ready to restore", GOOD);
                }
                if report.truncated {
                    pill(ui, "Not everything was checked", WARN);
                }
            });
            if report.cancelled {
                banner(
                    ui,
                    WARN,
                    "The check was cancelled before every location finished. What it found so far is shown below.",
                    None,
                );
            }
            if report.timed_out {
                banner(
                    ui,
                    WARN,
                    "The host reached its time limit before looking in every location. Search less, or check again when the cluster is stopped.",
                    None,
                );
            }
            for blocker in &report.readiness.blockers {
                banner(ui, WARN, &format!("{}: {}", blocker.title, blocker.detail), None);
            }
            let said = recheck == Some(STOP_ALL) && report.readiness.blockers.iter().any(|b| b.title == STILL_RUNNING);
            if let Some(why) = recheck {
                // The reason above names them already.
                if !said {
                    banner(ui, WARN, why, None);
                }
            } else if !blocked {
                banner(
                    ui,
                    GOOD,
                    if report.candidates.iter().any(|c| c.recovery_revision.is_some()) {
                        "Nothing is in the way. Restore from the tested backup below. Afterwards, check the player in game."
                    } else if report.remote_host.is_some() {
                        "Nothing is in the way. Test the backup in Backups, then restore from it. Afterwards, check the player in game."
                    } else {
                        "Nothing is in the way. Test a backup below, then restore from it. Afterwards, check the player in game."
                    },
                    None,
                );
            }
        });
    }

    fn backups(&mut self, ui: &mut Ui, found: &Found<'_>, action: &mut Option<InvestigationAction>) {
        let Found { report, recheck, ctx } = *found;
        card(ui, |ui| {
            card_title(
                ui,
                &format!("Backups that can bring this player back ({})", report.candidates.len()),
            );
            if report.candidates.is_empty() {
                ui.colored_label(MUTED, "No backup of this player was found.");
                if !report.uncertain_leads.is_empty() {
                    ui.colored_label(
                        MUTED,
                        format!(
                            "{} couldn't be confirmed as theirs. See What was checked.",
                            plural(report.uncertain_leads.len(), "backup file")
                        ),
                    );
                }
                let search = ui.add_enabled(ctx.backups_refusal.is_none(), styled("Search this server's backups", Look::Plain));
                if search.on_disabled_hover_text(ctx.backups_refusal.unwrap_or_default()).clicked() {
                    *action = Some(InvestigationAction::SearchBackups);
                }
                return;
            }
            let outcome = |c: &BackupCandidate| self.verification_outcomes.get(&recovery::key(c));
            // One backup at a time leads: the best one not tested yet, until one has passed.
            let passed = |c: &BackupCandidate| matches!(outcome(c), Some(CandidateVerificationOutcome::Verified(..)));
            let next = (!report.readiness.is_blocked() && recheck.is_none() && !report.candidates.iter().any(passed))
                .then(|| {
                    report
                        .candidates
                        .iter()
                        .position(|c| c.source == CandidateSource::WorldBackup && outcome(c).is_none())
                })
                .flatten();
            for (idx, candidate) in report.candidates.iter().enumerate() {
                ui.push_id(("o10-candidate", idx, &candidate.archive_path), |ui| {
                    entry_row(ui, |ui| self.backup(ui, found, candidate, (idx == 0, next == Some(idx)), action));
                });
                ui.add_space(4.0);
            }
        });
    }

    /// One backup. `best` marks the first of the list, `leads` the one whose test is the next step.
    fn backup(
        &mut self,
        ui: &mut Ui,
        found: &Found<'_>,
        candidate: &BackupCandidate,
        (best, leads): (bool, bool),
        action: &mut Option<InvestigationAction>,
    ) {
        let Found { report, recheck, ctx } = *found;
        let is_remote = ctx.remote_host.is_some();
        let blocked = report.readiness.is_blocked();
        let key = recovery::key(candidate);
        let when = when_text(candidate.timestamp);
        let testing_here = self.verification.as_ref().is_some_and(|v| v.key == key);
        let testing_any = self.verification.is_some();
        let outcome = self.verification_outcomes.get(&key).cloned();
        let failed = matches!(outcome, Some(CandidateVerificationOutcome::ArchiveFailed(_)));
        let world = candidate.source == CandidateSource::WorldBackup;
        let name = self.name();

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&candidate.server_name).strong().color(TEXT));
            ui.colored_label(MUTED, map_name(&candidate.map));
            ui.label(if candidate.timestamp.is_some() && !candidate.elapsed_text.is_empty() {
                format!("{when} ({})", candidate.elapsed_text)
            } else {
                when.clone()
            });
            pill(ui, candidate.source.label(), LINK);
            if candidate.manual {
                pill(ui, "Manual", GOOD);
            }
            match &outcome {
                Some(CandidateVerificationOutcome::Verified(..)) if !testing_here => pill(ui, "Tested, OK", GOOD),
                Some(CandidateVerificationOutcome::ArchiveFailed(_)) => pill(ui, "Test failed", BAD),
                Some(CandidateVerificationOutcome::Unavailable(_)) if !testing_here => pill(ui, "Couldn't be tested", WARN),
                _ => {}
            }
        });
        let moved = parse_incident_time(&self.incident_time_input).ok().flatten();
        let mut facts = Vec::new();
        if let (Some(moved), Some(made)) = (moved, candidate.timestamp) {
            let before = moved.signed_duration_since(made.naive_local()).num_seconds();
            let side = if before < 0 { "after" } else { "before" };
            facts.push(format!("Made {} {side} the transfer.", format_seconds(before.unsigned_abs())));
        } else if best && candidate.timestamp.is_some() {
            facts.push("The newest from this server.".into());
        }
        facts.push(lost_after(candidate.timestamp));
        small(ui, facts.join(" "), MUTED);

        ui.horizontal_wrapped(|ui| {
            if world && !is_remote {
                if testing_here {
                    if ui.button("Cancel test").clicked() {
                        self.cancel_verification();
                    }
                } else {
                    let label = if outcome.is_some() { "Test again" } else { "Test this backup" };
                    let look = if leads { Look::Primary } else { Look::Plain };
                    let test = ui.add_enabled(!testing_any, styled(label, look));
                    if spoken(test, &format!("Test backup from {when}"))
                        .on_disabled_hover_text("Wait for the current test to finish")
                        .on_hover_text("Reads the whole backup to make sure it is sound. Nothing is changed or restored.")
                        .clicked()
                    {
                        *action = Some(InvestigationAction::VerifyLocalArchive {
                            endpoint: candidate.endpoint.clone(),
                            map: candidate.map.clone(),
                            archive_path: candidate.archive_path.clone(),
                        });
                    }
                }
            } else if world {
                if ctx.can_review_host && !blocked {
                    if let (Some(revision), Some(crc)) = (&candidate.recovery_revision, &candidate.profile_crc32) {
                        if primary(ui, "Review and restore").clicked() {
                            *action = Some(InvestigationAction::ReviewHost {
                                endpoint: candidate.endpoint.clone(),
                                map: candidate.map.clone(),
                                archive: candidate.archive_path.to_string_lossy().into_owned(),
                                entry: candidate.entry_name.clone(),
                                revision: revision.clone(),
                                crc: crc.clone(),
                                incident: self.incident_time_input.clone(),
                                made: recovery::backup_words(&when, &candidate.elapsed_text),
                                restoring: recovery::restored_words(name.as_deref(), &candidate.server_name, &when),
                            });
                        }
                    }
                }
                let test = ui.add_enabled(ctx.can_verify_download, styled("Test a downloaded copy", Look::Plain));
                if test
                    .on_disabled_hover_text(ctx.backups_refusal.unwrap_or("Backups can't be tested for this host"))
                    .on_hover_text("Opens Backups, Test a download, to test a downloaded copy on this computer")
                    .clicked()
                {
                    *action = Some(InvestigationAction::OpenDownloadVerifier {
                        endpoint: candidate.endpoint.clone(),
                        map: candidate.map.clone(),
                    });
                }
            }

            let refusal = if world { ctx.backups_refusal } else { ctx.player_backups_refusal };
            let why = if failed {
                "This backup failed its test"
            } else if blocked {
                "Fix what is listed under Result first"
            } else {
                refusal.unwrap_or_default()
            };
            let open = ui.add_enabled(!blocked && refusal.is_none() && !failed, styled("Open in Backups", Look::Plain));
            if open
                .on_disabled_hover_text(why)
                .on_hover_text("Opens the Backups page, where you can review and confirm a restore")
                .clicked()
            {
                *action = Some(InvestigationAction::OpenServerBackups {
                    endpoint: candidate.endpoint.clone(),
                    map: candidate.map.clone(),
                    player_tab: !world,
                });
            }
        });
        if world
            && is_remote
            && ctx.can_review_host
            && !blocked
            && (candidate.recovery_revision.is_none() || candidate.profile_crc32.is_none())
        {
            small(ui, "To restore from here, stop the cluster, test this backup in Backups and check again within five minutes. Your account must be allowed to restore on every server in the cluster.", MUTED);
        }

        if testing_here {
            busy_line(ui, RichText::new("Testing the backup...").color(MUTED));
        } else if let Some(outcome) = &outcome {
            let (detail, wrong) = match outcome {
                CandidateVerificationOutcome::Verified(detail, _) => (detail, None),
                CandidateVerificationOutcome::ArchiveFailed(detail) => (detail, Some(BAD)),
                CandidateVerificationOutcome::Unavailable(detail) => (detail, Some(WARN)),
            };
            // The first line is for whoever looks into it. What follows says what went wrong.
            if let Some(colour) = wrong {
                small(ui, detail.split_once('\n').map_or(detail.as_str(), |(_, why)| why), colour);
            }
            egui::CollapsingHeader::new("Test details")
                .id_salt(("test-details", &candidate.archive_path))
                .show(ui, |ui| {
                    small(ui, detail, MUTED);
                    small(ui, file_line(candidate), MUTED);
                });
            if let (false, false, Some(request), CandidateVerificationOutcome::Verified(_, Some(stamp))) =
                (is_remote, testing_any, &self.scanned, outcome)
            {
                if recheck.is_none() && self.recovery.review(ui, name.as_deref(), request, report, candidate, stamp) {
                    *action = Some(InvestigationAction::ConfirmRecovery);
                }
            }
        }
    }

    /// The evidence behind the result. It opens by itself when something could not be read.
    fn what_was_checked(&mut self, ui: &mut Ui, report: &InvestigationReport) {
        let missed = unreadable(report);
        let title = if missed > 0 {
            format!("What was checked ({missed} couldn't be read)")
        } else {
            "What was checked".into()
        };
        card(ui, |ui| {
            egui::CollapsingHeader::new(RichText::new(title).family(semibold()).size(scale::LEAD))
                .id_salt(("what-was-checked", self.visit, report.scanned_at))
                .default_open(missed > 0)
                .show(ui, |ui| self.evidence(ui, report));
        });
    }

    fn evidence(&mut self, ui: &mut Ui, report: &InvestigationReport) {
        if ui.button("Copy summary").clicked() {
            ui.ctx().copy_text(plain_summary(report));
        }
        ui.label(RichText::new(format!("Account ID: {}", report.eos_id)).monospace().color(TEXT));
        if !report.account_names.is_empty() {
            small(ui, format!("Account names: {}", report.account_names.join(", ")), MUTED);
        }
        if !report.survivor_names.is_empty() {
            small(ui, format!("Known survivor names: {}", report.survivor_names.join(", ")), MUTED);
        }
        small(
            ui,
            format!("{} Tribe files seen: {}.", places_checked(report), report.tribe_files_seen),
            MUTED,
        );
        small(ui, "A missing .arkprofile file doesn't have to mean the character is lost.", MUTED);

        if !report.issues.is_empty() {
            ui.add_space(8.0);
            card_title(ui, &format!("Problems during the check ({})", report.issues.len()));
            for issue in &report.issues {
                let colour = if issue.kind.hides_evidence() { BAD } else { WARN };
                let place = issue.path.as_ref().map(|p| format!(" ({})", p.display())).unwrap_or_default();
                small(ui, format!("{}: {}{place}", issue.scope, issue.detail), colour);
            }
        }

        ui.add_space(8.0);
        card_title(ui, &format!("Current profile files ({})", report.live_profiles.len()));
        if report.live_profiles.is_empty() {
            ui.colored_label(
                MUTED,
                "No matching .arkprofile or .profilebak file was found in the inspected save folders. The survivor may be uploaded in cluster storage or on another map.",
            );
        }
        for live in &report.live_profiles {
            ui.push_id(("o10-live", &live.endpoints, &live.path), |ui| {
                entry_row(ui, |ui| live_file(ui, live, report.remote_host.is_some()));
            });
            ui.add_space(4.0);
        }

        ui.add_space(8.0);
        card_title(ui, &format!("Cluster transfer clues ({})", report.transfer_clues.len()));
        if report.transfer_clues.is_empty() {
            ui.colored_label(
                MUTED,
                "No files matching this EOS ID were found in the inspected cluster transfer folders.",
            );
        }
        for clue in &report.transfer_clues {
            entry_row(ui, |ui| transfer_file(ui, clue));
            ui.add_space(4.0);
        }

        if !report.candidates.is_empty() {
            ui.add_space(8.0);
            card_title(ui, &format!("Backup files ({})", report.candidates.len()));
            for c in &report.candidates {
                let cluster = match c.cluster_id.trim() {
                    "" => String::new(),
                    id => format!(", cluster {id}"),
                };
                small(ui, format!("{}{cluster}: {}", c.server_name, file_line(c)), MUTED);
            }
        }

        if !report.uncertain_leads.is_empty() {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                card_title(ui, &format!("Uncertain leads ({})", report.uncertain_leads.len()));
                if chip(
                    ui,
                    self.show_uncertain,
                    if self.show_uncertain { "Hide leads" } else { "Show leads" },
                ) {
                    self.show_uncertain = !self.show_uncertain;
                }
            });
            small(
                ui,
                "These couldn't be confirmed as this player's, so they are never offered for a restore.",
                MUTED,
            );
            if self.show_uncertain {
                for lead in &report.uncertain_leads {
                    small(
                        ui,
                        format!(
                            "{} ({}) {}: {} in {}: {}",
                            lead.server_name,
                            map_name(&lead.map),
                            when_text(lead.timestamp),
                            lead.entry_name,
                            file_name(&lead.archive_path),
                            lead.reason
                        ),
                        WARN,
                    );
                }
            }
        }

        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            card_title(ui, &format!("Timeline ({})", report.timeline.len()));
            if chip(
                ui,
                self.show_timeline,
                if self.show_timeline { "Hide timeline" } else { "Show timeline" },
            ) {
                self.show_timeline = !self.show_timeline;
            }
        });
        if self.show_timeline {
            if report.timeline.is_empty() {
                ui.colored_label(MUTED, "No timeline events recorded for this EOS ID.");
            }
            for event in &report.timeline {
                entry_row(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&event.time_text).strong().color(TEXT));
                        pill(
                            ui,
                            event.layer.label(),
                            match event.layer {
                                IdentityLayer::Account => LINK,
                                IdentityLayer::Survivor => GOOD,
                                IdentityLayer::TransferClue => WARN,
                            },
                        );
                        ui.colored_label(MUTED, &event.server_name);
                    });
                    small(ui, &event.summary, TEXT);
                    small(ui, &event.detail, MUTED);
                });
                ui.add_space(4.0);
            }
        }
    }
}

fn live_file(ui: &mut Ui, live: &LiveProfileFinding, remote: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(live.server_names.join(", ")).strong().color(TEXT));
        ui.colored_label(MUTED, map_name(&live.map));
        pill(
            ui,
            match live.kind {
                LiveProfileKind::ActiveArkProfile => "Active .arkprofile",
                LiveProfileKind::GameBackupProfileBak => ".profilebak",
            },
            if live.size > 0 { LINK } else { WARN },
        );
        if live.server_running {
            pill(ui, "Server running", WARN);
        }
        if live.save_in_progress {
            pill(ui, "Save in progress", WARN);
        }
    });
    small(
        ui,
        format!(
            "Size: {}, modified: {}, {}: {}",
            format_size(live.size),
            when_text(live.modified),
            if remote { "file" } else { "path" },
            live.path.display()
        ),
        MUTED,
    );
    if let Some(configured) = &live.configured_differs {
        small(ui, format!("Configured path differs: {}", configured.display()), WARN);
    } else if let Some(note) = &live.path_differs_note {
        small(ui, note, WARN);
    }
}

fn transfer_file(ui: &mut Ui, clue: &TransferClue) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(format!("Cluster {}", clue.cluster_id)).strong().color(TEXT));
        pill(ui, "Transfer clue only", WARN);
        if clue.any_server_running {
            pill(ui, "Cluster server running", WARN);
        }
    });
    small(
        ui,
        format!(
            "File: {}, size: {}, modified: {}, servers: {}",
            clue.file_name,
            format_size(clue.size),
            when_text(clue.modified),
            clue.server_names.join(", ")
        ),
        MUTED,
    );
    if let Some(configured) = &clue.configured_differs {
        small(ui, format!("Configured cluster path differs: {}", configured.display()), WARN);
    } else if let Some(note) = &clue.path_differs_note {
        small(ui, note, WARN);
    }
}
