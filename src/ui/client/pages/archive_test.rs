//! The host reads its own ZIP. A test is informational and never authorizes a restore.
use super::*;

const PREFIX: &str = "archive-test:";

pub(super) struct Test {
    host: String,
    profile: String,
    file: String,
    job: Option<String>,
    pending: Option<(String, Instant)>,
    next: Instant,
    cancelling: bool,
    pub(super) done: bool,
    passed: bool,
    stamp: Option<(String, u64)>,
    cancelled: bool,
    message: String,
}

impl Test {
    pub(super) fn new(host: String, profile: String, file: String) -> Self {
        Self {
            host,
            profile,
            file,
            job: None,
            pending: None,
            next: Instant::now(),
            cancelling: false,
            done: false,
            passed: false,
            stamp: None,
            cancelled: false,
            message: "Starting backup test…".into(),
        }
    }

    fn request(&self) -> Value {
        let mut body = json!({"hostId": self.host, "fileName": self.file});
        if let Some(job) = &self.job {
            body["jobId"] = json!(job);
            if self.cancelling {
                body["cancel"] = json!(true);
            }
        }
        body
    }

    fn stop(&mut self, why: String) {
        self.message = why;
        self.done = true;
        self.passed = false;
    }

    fn accept(&mut self, reply: &Value) {
        let job = reply["jobId"].as_str().unwrap_or_default();
        let status = reply["status"].as_str().unwrap_or_default();
        let success = status == "completed";
        let terminal = matches!(status, "completed" | "failed" | "cancelled");
        let checked = reply["checkedFiles"].as_u64();
        let total = reply["totalFiles"].as_u64();
        if reply["hostId"] != self.host
            || reply["profileId"] != self.profile
            || reply["id"] != self.profile
            || reply["fileName"] != self.file
            || job.len() != 16
            || !job.bytes().all(|b| b.is_ascii_hexdigit())
            || self.job.as_ref().is_some_and(|id| id != job)
            || (self.job.is_none() != (status == "started"))
            || (!terminal && !matches!(status, "started" | "running" | "cancelling"))
            || reply["verified"] != success
            || (success && (total.unwrap_or_default() == 0 || total != checked || total != reply["files"].as_u64()))
        {
            self.stop("The host returned a different or incomplete backup test. Refresh the list and try again.".into());
            return;
        }
        self.job = Some(job.to_owned());
        self.done = terminal;
        self.passed = success;
        self.cancelled = status == "cancelled";
        self.message = reply["message"].as_str().unwrap_or("No details from the host.").to_owned();
        if !terminal {
            if let (Some(count), Some(total @ 1..)) = (checked, total) {
                let bytes = crate::process::format_bytes(reply["expandedBytes"].as_u64().unwrap_or_default());
                self.message = format!("{} {count} of {total} files checked, {bytes} read.", self.message);
            }
            self.next = Instant::now() + Duration::from_millis(if self.cancelling { 250 } else { 750 });
        }
    }
}

pub(super) fn start(link: &mut ClientLink, host: String, profile: String, file: String) {
    link.pages.archive_test = Some(Test::new(host, profile, file));
}

pub(super) fn eligible(row: &Value) -> bool {
    row["verified"] == true && row["owner"] == "this_server" && row["incomplete"] == false
}

#[derive(Default)]
pub(super) struct History {
    host: String,
    profile: String,
    listed_at: Option<Instant>,
    failures: std::collections::BTreeMap<String, (String, u64)>,
}

impl History {
    fn refresh(&mut self, host: &str, profile: &str, listing: &remote_host::Fetched, test: Option<&mut Test>) -> bool {
        if self.host != host || self.profile != profile {
            *self = Self {
                host: host.into(),
                profile: profile.into(),
                ..Default::default()
            };
        }
        if self.listed_at == Some(listing.at) && test.as_ref().is_none_or(|t| t.stamp.is_some()) {
            return true;
        }
        if test.is_none() && self.failures.is_empty() {
            return true;
        }
        let Some(rows) = listing.result.as_ref().ok().and_then(|body| body["backups"].as_array()) else {
            return false;
        };
        let items: std::collections::HashMap<_, _> = rows
            .iter()
            .filter(|row| eligible(row))
            .filter_map(|row| Some((row["fileName"].as_str()?, (row["utc"].as_str()?, row["sizeBytes"].as_u64()?))))
            .collect();
        self.failures
            .retain(|file, (utc, size)| items.get(file.as_str()) == Some(&(utc.as_str(), *size)));
        self.listed_at = Some(listing.at);
        let Some(test) = test else { return true };
        let Some(&(utc, size)) = items.get(test.file.as_str()) else {
            return false;
        };
        if test.stamp.as_ref().is_some_and(|(old, bytes)| old != utc || *bytes != size) {
            return false;
        }
        test.stamp = Some((utc.into(), size));
        true
    }
}

/// Only consume a response once, from the connection that requested it.
pub(super) fn panel(link: &mut ClientLink, ui: &mut Ui, profile: &str, listing: Option<&remote_host::Fetched>) -> Option<String> {
    let connected = link.refusal_for("backupTest", profile).is_none() && link.refusal("backups").is_none();
    let enabled = connected
        && listing
            .and_then(|f| f.result.as_ref().ok())
            .is_some_and(|body| super::backup_granted(body, "verify"));
    let state = &mut link.pages.archive_test;
    let mut view = lock(&link.session.view);
    // Hide the old receipt and stop polling until we have a fresh authorised list.
    // Never carry the job across a refusal, connection change or profile switch.
    let history = &mut link.pages.archive_history;
    if connected
        && history.profile == profile
        && view.host_id.as_ref() == Some(&history.host)
        && view.servers.iter().any(|s| s.id == profile)
        && history.listed_at.is_some_and(|at| at.elapsed() < READ_AGAIN * 4)
        && view
            .interrupted_listing
            .as_ref()
            .is_some_and(|(key, at)| key == &format!("backups:{profile}") && listing.is_some_and(|f| f.result.is_err() && f.at == *at))
    {
        return None;
    }
    let host = view.host_id.clone().filter(|id| {
        enabled
            && !id.is_empty()
            && view.machine.conn.is_live()
            && view.servers.iter().any(|s| s.id == profile)
            && listing
                .and_then(|f| f.result.as_ref().ok())
                .is_some_and(|body| body["profileId"] == profile && body["hostId"] == *id && body["backups"].is_array())
    });
    let listed = if let (Some(id), Some(listing)) = (&host, listing) {
        history.refresh(id, profile, listing, state.as_mut())
    } else {
        *history = History::default();
        false
    };
    if !listed
        || state
            .as_ref()
            .is_some_and(|t| Some(&t.host) != host.as_ref() || t.profile != profile)
    {
        if let Some(mut abandoned) = state.take().filter(|old| {
            connected
                && !old.done
                && old.job.is_some()
                && view.machine.conn.is_live()
                && view.host_id.as_ref() == Some(&old.host)
                && view.servers.iter().any(|s| s.id == old.profile)
        }) {
            abandoned.cancelling = true;
            link.session.send(Command::Preview {
                key: format!("{PREFIX}{}", crate::config::new_id()),
                operation: "backupTest",
                path: profile_path(&abandoned.profile, "backups/test"),
                body: abandoned.request(),
            });
        }
    }
    let pending = state.as_ref().and_then(|test| test.pending.as_ref());
    view.reads
        .retain(|key, _| !key.starts_with(PREFIX) || pending.is_some_and(|(current, _)| key == current));
    let answer = pending.and_then(|(key, sent)| view.reads.remove(key).filter(|answer| answer.at >= *sent));
    drop(view);
    let earlier: Vec<_> = history
        .failures
        .keys()
        .filter(|file| state.as_ref().is_none_or(|test| test.file != file.as_str()))
        .collect();
    if !earlier.is_empty() {
        ui.collapsing(format!("Earlier tests without a pass ({})", earlier.len()), |ui| {
            for file in earlier {
                ui.label(file);
            }
        });
    }
    let Some(test) = state.as_mut() else { return host };
    if let Some((_, sent)) = &test.pending {
        if let Some(answer) = answer {
            test.pending = None;
            match answer.result {
                // On returning to the page, ask the host to revalidate an old
                // success against the current file before displaying it.
                Ok(body) if test.job.is_some() && body["verified"] == true && answer.at.elapsed() >= PLAN_WAIT => {
                    test.next = Instant::now();
                }
                Ok(body) => test.accept(&body),
                Err(why) => test.stop(why),
            }
        } else if sent.elapsed() >= PLAN_WAIT {
            test.pending = None;
            test.stop("No response from the host. The test may still be running.".into());
        }
    }
    if test.passed {
        history.failures.remove(&test.file);
    } else if test.done && !test.cancelled {
        if let Some(stamp) = &test.stamp {
            history.failures.entry(test.file.clone()).or_insert_with(|| stamp.clone());
        }
    }
    let mut dismiss = false;
    ui.horizontal_wrapped(|ui| {
        ui.strong(if test.done { "Last host backup test" } else { "Host backup test" });
        if test.done {
            dismiss = ui.add(styled("Dismiss", Look::Plain)).clicked();
        } else if ui.add_enabled(!test.cancelling, styled("Cancel test", Look::Plain)).clicked() {
            test.cancelling = true;
            test.next = Instant::now();
        }
        ui.label(&test.file);
    });
    if test.done {
        banner(ui, if test.passed { GOOD } else { WARN }, &test.message, None);
    } else {
        busy_line(ui, &test.message);
        if test.pending.is_none() && Instant::now() >= test.next {
            let key = format!("{PREFIX}{}", crate::config::new_id());
            test.pending = Some((key.clone(), Instant::now()));
            link.session.send(Command::Preview {
                key,
                operation: "backupTest",
                path: profile_path(profile, "backups/test"),
                body: test.request(),
            });
        }
        ui.ctx().request_repaint_after(Duration::from_millis(200));
    }
    if dismiss {
        *state = None;
    }
    host
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> (Test, Value) {
        let mut test = Test::new("host".into(), "map".into(), "save.zip".into());
        assert_eq!(test.request(), json!({"hostId":"host","fileName":"save.zip"}));
        let mut reply = json!({"hostId":"host", "profileId":"map", "id":"map", "fileName":"save.zip",
            "jobId":"abcde01234567890", "status":"started", "verified":false});
        test.accept(&reply);
        assert!(!test.done);
        reply["status"] = json!("completed");
        reply["verified"] = json!(true);
        for field in ["files", "checkedFiles", "totalFiles"] {
            reply[field] = json!(2);
        }
        (test, reply)
    }

    #[test]
    fn rejects_wrong_host_profile_file_job_and_incomplete_receipts() {
        for field in [
            "hostId",
            "profileId",
            "id",
            "fileName",
            "jobId",
            "totalFiles",
            "checkedFiles",
            "files",
            "verified",
        ] {
            let (mut test, mut reply) = started();
            reply[field] = json!("0000000000000000");
            test.accept(&reply);
            assert!(test.done && !test.passed, "{field}");
        }
        let (mut test, reply) = started();
        test.accept(&reply);
        assert!(test.done && test.passed);
    }

    #[test]
    fn failure_history_survives_dismissal_and_rotation_but_never_changes_hosts() {
        let mut history = History::default();
        let mut listing = remote_host::Fetched {
            at: Instant::now(),
            result: Ok(
                json!({"backups":[{"fileName":"a.zip","utc":"now","sizeBytes":20,"owner":"this_server",
                "incomplete":false,"verified":true}]}),
            ),
        };
        assert!(history.refresh("host", "map", &listing, None));
        for file in ["a.zip", "b.zip"] {
            history.failures.insert(file.into(), ("now".into(), 20));
        }
        let mut rotated = Test::new("host".into(), "map".into(), "b.zip".into());
        assert!(!history.refresh("host", "map", &listing, Some(&mut rotated)));
        assert!(history.refresh("host", "map", &listing, None));
        assert_eq!(history.failures.len(), 1);
        assert!(history.failures.contains_key("a.zip"));
        assert!(history.refresh("other-host", "map", &listing, None));
        assert!(history.failures.is_empty());
        history.failures.insert("a.zip".into(), ("now".into(), 20));
        listing.result.as_mut().unwrap()["backups"][0]["sizeBytes"] = json!(21);
        listing.at += Duration::from_secs(1);
        assert!(history.refresh("other-host", "map", &listing, None));
        assert!(history.failures.is_empty());
    }

    #[test]
    fn cancellation_keeps_the_original_scope_and_does_not_pass() {
        let (mut test, mut reply) = started();
        test.cancelling = true;
        assert_eq!(
            test.request(),
            json!({"hostId":"host","fileName":"save.zip","jobId":"abcde01234567890","cancel":true})
        );
        reply["status"] = json!("cancelled");
        reply["verified"] = json!(false);
        test.accept(&reply);
        assert!(test.done && !test.passed);
    }
}
