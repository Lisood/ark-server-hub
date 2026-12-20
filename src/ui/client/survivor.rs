//! Bind a guided recovery to its scan, then follow only the accepted host job.
//! A lost reply must never cause another restore request.
use super::*;
use crate::ui::players::investigate::InvestigationInputs;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct Review {
    pub(in crate::ui) host: String,
    pub(in crate::ui) map: String,
    pub(in crate::ui) crc: String,
    pub(in crate::ui) anchor: String,
    pub(in crate::ui) inputs: InvestigationInputs,
}

impl Review {
    pub(super) fn lines(&self, view: &remote_host::View, profile: &str, request: &Value, reply: &Value) -> Option<Vec<String>> {
        let plan = &reply["plan"];
        let target = &plan["targets"];
        let entry = request["file"].as_str()?;
        let archive = request["backupFileName"].as_str()?;
        let action = if target["replacesProfile"].as_bool()? {
            "Replace"
        } else {
            "Create"
        };
        if !view.machine.conn.is_live()
            || view.host_id.as_ref() != Some(&self.host)
            || !view.has_operation("survivorRecovery")
            || !view.has_operation("backupRestore")
            || !view.has_operation("jobs")
            || !view
                .servers
                .iter()
                .any(|s| s.id == profile && s.map == self.map && s.state == "stopped")
            || reply["hostId"] != self.host
            || plan["host"] != self.host
            || plan["operation"] != "backup_restore"
            || plan["id"].as_str()?.is_empty()
            || target["profileId"] != profile
            || target["name"].as_str()?.trim().is_empty()
            || target["state"] != "stopped"
            || target["playersOnline"] != 0
            || target["ownerEndpoint"] != profile
            || target["scope"] != "survivor"
            || target["allowOtherOwner"] != false
            || target["map"] != self.map
            || target["profileCrc32"] != self.crc
            || target["recoveryRevision"] != request["recoveryRevision"].as_str()?
            || target["backupFileName"] != archive
            || target["file"] != entry
            || target["matchedFiles"] != json!([entry])
        {
            return None;
        }
        Some(vec![
            format!("{action} {entry} on {}", self.map),
            format!("Server {} ({profile})", target["name"].as_str()?),
            format!("Backup {archive}"),
            format!("Entry CRC32 {}", self.crc),
            "Keep the affected maps stopped. Undo requires the restored profile to remain unchanged.".into(),
        ])
    }
}

pub(super) struct Watch {
    review: Review,
    plan: String,
    profile: String,
    started: Instant,
    waiting: bool,
    sent: Option<Instant>,
    job: Option<String>,
}

enum Status {
    Pending,
    Verified,
    Failed,
    Cancelled,
    Refused,
    Unconfirmed,
}

impl Watch {
    pub(super) fn new(review: Review, plan: String, profile: String) -> Self {
        Self {
            review,
            plan,
            profile,
            started: Instant::now(),
            waiting: false,
            sent: None,
            job: None,
        }
    }

    fn check(&mut self, link: &ClientLink) -> Status {
        // Only one watch per session. A single slot bounds late replies after a timeout.
        let key = "survivor-job";
        let mut view = lock(&link.session.view);
        if self.started.elapsed() >= Duration::from_secs(180) || view.host_id.as_ref() != Some(&self.review.host) {
            return Status::Unconfirmed;
        }
        // A failed background refresh doesn't invalidate the accepted job. Keep its reply
        // until the session is live again, without attempting another restore.
        if matches!(view.machine.conn, remote_host::Conn::Stale { .. }) {
            return Status::Pending;
        }
        let reply = view
            .reads
            .remove(key)
            .filter(|reply| self.waiting && self.sent.is_some_and(|at| reply.at >= at));
        if !view.machine.conn.is_live()
            || !view.has_operation("survivorRecovery")
            || !view.has_operation("backupRestore")
            || !view.has_operation("jobs")
            || !view.servers.iter().any(|s| s.id == self.profile && s.map == self.review.map)
        {
            return Status::Unconfirmed;
        }
        if self.job.is_none() {
            let record = view
                .commands
                .iter()
                .find(|c| c.profile == self.profile && c.operation() == "backupRestore" && c.plan_id() == Some(self.plan.as_str()));
            match record.map(|c| &c.outcome) {
                None | Some(Outcome::Sending) => return Status::Pending,
                Some(Outcome::Accepted { job: Some(id) }) if !id.is_empty() => self.job = Some(id.clone()),
                Some(Outcome::Failed(_)) => return Status::Refused,
                _ => return Status::Unconfirmed,
            }
        }
        let job = self.job.as_deref().expect("accepted above");
        if let Some(reply) = reply {
            self.waiting = false;
            let Ok(result) = &reply.result else { return Status::Pending };
            let current = &result["job"];
            if result["hostId"] != self.review.host || current["hostId"] != self.review.host || current["id"] != job {
                return Status::Unconfirmed;
            }
            match current["state"].as_str() {
                Some("succeeded") => return Status::Verified,
                Some("failed") => return Status::Failed,
                Some("cancelled") => return Status::Cancelled,
                Some("accepted" | "running" | "waiting_for_decision") => {}
                _ => return Status::Unconfirmed,
            }
        } else if self.waiting {
            return if self.sent.is_some_and(|at| at.elapsed() < PLAN_WAIT) {
                Status::Pending
            } else {
                Status::Unconfirmed
            };
        }
        drop(view);
        if self.sent.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)) {
            self.waiting = true;
            self.sent = Some(Instant::now());
            link.session.send(Command::Read {
                key: key.into(),
                operation: "jobs",
                path: format!("/api/host/1/jobs/{}", segment(job)),
            });
        }
        Status::Pending
    }
}

impl App {
    pub(super) fn poll_survivor_restore(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(mut watch) = link.recovery.take() else { return };
        match watch.check(link) {
            Status::Pending => {
                link.recovery = Some(watch);
                ctx.request_repaint_after(Duration::from_millis(500));
            }
            Status::Verified => {
                let rescanning = self.rescan_recovered_survivor(&watch.review.inputs, &watch.review.anchor);
                self.engine.toast(if rescanning {
                    "Survivor restored. Scanning again. Check the survivor in game before reopening the cluster."
                } else {
                    "Survivor restored. Rescan in Find survivor and check in game before reopening the cluster."
                });
            }
            Status::Failed => self
                .engine
                .toast_error("Survivor recovery failed on the host. Check the host log before retrying."),
            Status::Cancelled => self
                .engine
                .toast_error("The host cancelled survivor recovery. Scan again before retrying."),
            Status::Refused => self
                .engine
                .toast_error("The restore request failed. Check the command result and scan again."),
            Status::Unconfirmed => {
                let check = watch
                    .job
                    .as_deref()
                    .map_or_else(|| "the command result".to_string(), |id| format!("job {id}"));
                self.engine.toast_error(format!(
                    "Survivor recovery was not confirmed. Check {check} on the original host before retrying."
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::client::tests::{live_host, sent};

    fn review() -> Review {
        Review {
            host: "stub-host".into(),
            map: "Ragnarok_WP".into(),
            crc: "01020304".into(),
            anchor: "two".into(),
            inputs: Default::default(),
        }
    }

    #[test]
    fn survivor_preview_requires_the_exact_reviewed_file_owner_map_and_crc() {
        let (app, _) = live_host(&["backupRestore", "survivorRecovery", "jobs"], json!({}));
        let view = lock(&app.client.as_ref().unwrap().session.view);
        let request = json!({"file":"one.arkprofile","backupFileName":"save.zip","recoveryRevision":"revision"});
        let reply = json!({"hostId":"stub-host","plan":{"id":"p","host":"stub-host","operation":"backup_restore",
            "targets":{"profileId":"two","name":"Ragnarok","state":"stopped","playersOnline":0,"ownerEndpoint":"two","allowOtherOwner":false,"scope":"survivor","map":"Ragnarok_WP",
            "profileCrc32":"01020304","replacesProfile":true,"recoveryRevision":"revision","backupFileName":"save.zip",
            "file":"one.arkprofile","matchedFiles":["one.arkprofile"]}}});
        let lines = review().lines(&view, "two", &request, &reply).unwrap();
        assert!(lines[0].contains("Replace one.arkprofile"));
        assert!(lines[1].contains("Ragnarok (two)"));
        for key in [
            "name",
            "state",
            "playersOnline",
            "file",
            "map",
            "profileCrc32",
            "ownerEndpoint",
            "profileId",
            "scope",
            "allowOtherOwner",
            "recoveryRevision",
            "matchedFiles",
            "backupFileName",
            "replacesProfile",
        ] {
            let mut changed = reply.clone();
            changed["plan"]["targets"][key] = Value::Null;
            assert!(review().lines(&view, "two", &request, &changed).is_none(), "{key}");
        }
    }

    #[test]
    fn survivor_job_is_polled_without_resubmitting_and_requires_original_receipt() {
        let (app, commands) = live_host(&["backupRestore", "survivorRecovery", "jobs"], json!({}));
        let link = app.client.as_ref().unwrap();
        let mut watch = Watch::new(review(), "plan".into(), "two".into());
        lock(&link.session.view)
            .commands
            .push(remote_host::CommandRecord::accepted_for_test("two", "backupRestore", "unrelated"));
        assert!(matches!(watch.check(link), Status::Pending));
        assert!(sent(&commands).is_empty());
        let mut record = remote_host::CommandRecord::accepted_for_test("two", "backupRestore", "original");
        record.restore_plan = Some("plan".into());
        lock(&link.session.view).commands.push(record);
        assert!(matches!(watch.check(link), Status::Pending));
        let requests = sent(&commands);
        let [Command::Read {
            key,
            path,
            operation: "jobs",
        }] = requests.as_slice()
        else {
            panic!()
        };
        assert_eq!(path, "/api/host/1/jobs/original");
        let stale = watch.sent.unwrap() - Duration::from_secs(1);
        lock(&link.session.view).reads.insert(
            key.clone(),
            remote_host::Fetched {
                at: stale,
                result: Err("stale".into()),
            },
        );
        assert!(matches!(watch.check(link), Status::Pending));
        watch.sent = Some(Instant::now() - PLAN_WAIT);
        assert!(matches!(watch.check(link), Status::Unconfirmed));
        assert!(sent(&commands).is_empty());
        lock(&link.session.view).machine.conn = remote_host::Conn::Stale { since: Instant::now() };
        lock(&link.session.view).reads.insert(
            key.clone(),
            remote_host::Fetched {
                at: Instant::now(),
                result: Err("connection dropped".into()),
            },
        );
        assert!(matches!(watch.check(link), Status::Pending));
        assert!(watch.waiting);
        lock(&link.session.view).machine.conn = remote_host::Conn::Live;
        assert!(matches!(watch.check(link), Status::Pending));
        assert!(!watch.waiting);
        assert!(matches!(watch.check(link), Status::Pending));
        assert!(
            matches!(sent(&commands).as_slice(), [Command::Read { operation: "jobs", path, .. }] if path == "/api/host/1/jobs/original")
        );
        for (host, id, state, success) in [
            ("stub-host", "original", "waiting_for_decision", false),
            ("stub-host", "original", "running", false),
            ("other", "original", "succeeded", false),
            ("stub-host", "foreign", "succeeded", false),
            ("stub-host", "original", "failed", false),
            ("stub-host", "original", "cancelled", false),
            ("stub-host", "original", "succeeded", true),
        ] {
            watch.waiting = true;
            watch.sent = Some(Instant::now());
            let result = Ok(json!({"hostId":"stub-host","job":{"hostId":host,"id":id,"state":state}}));
            lock(&link.session.view).reads.insert(
                key.clone(),
                remote_host::Fetched {
                    at: Instant::now(),
                    result,
                },
            );
            let outcome = watch.check(link);
            assert_eq!(matches!(outcome, Status::Verified), success);
            assert_eq!(
                matches!(outcome, Status::Pending),
                matches!(state, "running" | "waiting_for_decision")
            );
            assert_eq!(matches!(outcome, Status::Failed), state == "failed");
            assert_eq!(matches!(outcome, Status::Cancelled), state == "cancelled");
        }
        for outcome in [Outcome::Failed("stale".into()), Outcome::Unknown, Outcome::Accepted { job: None }] {
            let refused = matches!(outcome, Outcome::Failed(_));
            lock(&link.session.view).commands[1].outcome = outcome;
            let mut fresh = Watch::new(review(), "plan".into(), "two".into());
            let status = fresh.check(link);
            assert_eq!(matches!(status, Status::Refused), refused);
            assert_eq!(matches!(status, Status::Unconfirmed), !refused);
        }
        assert!(sent(&commands).is_empty());
    }
}
