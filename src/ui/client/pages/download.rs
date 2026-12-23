//! Save an owned archive locally. The connection worker never retains archive data.
use super::*;
use crate::host_client::download::Download;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc, Arc,
};

#[derive(Default)]
pub(super) struct Panel {
    scope: (String, String),
    selected: String,
    picking: Option<(String, String, Value)>,
    active: Option<Transfer>,
    result: Option<Result<(), String>>,
}

impl Panel {
    fn select_profile(&mut self, host: &str, profile: &str) {
        if self.scope.0 != host || self.scope.1 != profile {
            // Dropping a transfer requests cancellation, including during a pending read.
            *self = Self {
                scope: (host.to_owned(), profile.to_owned()),
                ..Self::default()
            };
        }
    }
}

struct Transfer {
    cancel: Arc<AtomicBool>,
    written: Arc<AtomicU64>,
    total: u64,
    file: String,
    done: mpsc::Receiver<Result<(), String>>,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

const INTERRUPTED: &str = "The download was interrupted. Refresh the backup list and try again.";

fn save(mut download: Download, path: String, send: mpsc::Sender<Command>, cancel: &AtomicBool, written: &AtomicU64) -> Result<(), String> {
    while !cancel.load(Ordering::Acquire) {
        let (reply, response) = mpsc::channel();
        send.send(Command::Download {
            path: path.clone(),
            body: download.request(),
            reply,
        })
        .map_err(|_| INTERRUPTED)?;
        let chunk = response.recv_timeout(Duration::from_secs(75)).map_err(|_| INTERRUPTED)??;
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let complete = download.receive(&chunk).map_err(|err| err.to_string())?;
        written.store(download.progress().0, Ordering::Release);
        if complete {
            return Ok(());
        }
    }
    Err("Download cancelled.".into())
}

fn begin(session: &Session, host: String, profile: String, row: Value, dest: std::path::PathBuf) -> std::io::Result<Transfer> {
    let (tx, done) = mpsc::channel();
    let transfer = Transfer {
        cancel: Arc::new(AtomicBool::new(false)),
        written: Arc::new(AtomicU64::new(0)),
        total: row["sizeBytes"].as_u64().unwrap_or_default(),
        file: row["fileName"].as_str().unwrap_or_default().into(),
        done,
    };
    let cancel = transfer.cancel.clone();
    let written = transfer.written.clone();
    let send = session.download_sender();
    std::thread::Builder::new().name("backup-download".into()).spawn(move || {
        let result = Download::new(&host, &profile, &row, &dest)
            .map_err(|err| err.to_string())
            .and_then(|download| save(download, profile_path(&profile, "backups/download"), send, &cancel, &written));
        let _ = tx.send(result);
    })?;
    Ok(transfer)
}

fn offered<'a>(body: &'a Value, host: &str, profile: &str) -> Option<&'a [Value]> {
    if host.is_empty() || body["hostId"] != host || body["profileId"] != profile || body["backupGrants"]["download"] != true {
        return None;
    }
    Some(body["backups"].as_array()?.as_slice())
}

pub(super) fn panel(link: &mut ClientLink, ui: &mut Ui, profile: &str, listing: Option<&remote_host::Fetched>) {
    let connected = link.refusal("backupDownload").is_none() && link.refusal("backups").is_none();
    let host = lock(&link.session.view).host_id.clone().unwrap_or_default();
    let state = &mut link.pages.download;
    state.select_profile(&host, profile);
    if let Some(job) = &state.active {
        match job.done.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {
                ui.label(format!("Downloading {}", job.file));
                ui.add(egui::ProgressBar::new(job.written.load(Ordering::Acquire) as f32 / job.total.max(1) as f32).show_percentage());
                if ui.button("Cancel download").clicked() {
                    job.cancel.store(true, Ordering::Release);
                }
                ui.ctx().request_repaint_after(Duration::from_millis(200));
                return;
            }
            outcome => state.result = Some(outcome.unwrap_or_else(|_| Err(INTERRUPTED.into()))),
        }
        state.active = None;
    }
    if let Some(result) = &state.result {
        match result {
            Ok(()) => {
                ui.label("Backup saved to the chosen file.");
            }
            Err(msg) => {
                ui.colored_label(WARN, msg);
            }
        }
        if ui.button("Dismiss download result").clicked() {
            state.result = None;
        }
    }
    let rows = listing
        .filter(|_| connected)
        .and_then(|f| f.result.as_ref().ok())
        .and_then(|body| offered(body, &host, profile));
    let key = ("host-zip", &host, profile);
    let picked = dialogs::finished_pick(ui.ctx(), key);
    let Some(rows) = rows else {
        state.picking = None;
        return;
    };
    let eligible =
        |r: &&Value| r["downloadTicket"].is_string() && r["ownerEndpoint"] == profile && r["verified"] == true && r["incomplete"] == false;
    if let Some(dest) = picked {
        if let Some((h, p, row)) = state.picking.take().filter(|(h, p, row)| {
            h == &host
                && p == profile
                && rows
                    .iter()
                    .filter(eligible)
                    .any(|r| r["fileName"] == row["fileName"] && r["sizeBytes"] == row["sizeBytes"])
        }) {
            match begin(&link.session, h, p, row, dest) {
                Ok(transfer) => {
                    state.active = Some(transfer);
                    state.result = None;
                    ui.ctx().request_repaint();
                }
                Err(err) => state.result = Some(Err(err.to_string())),
            }
        } else {
            state.result = Some(Err("The backup selection changed. Choose the archive again.".into()));
        }
        return;
    }
    if !rows.iter().any(|r| eligible(&r)) {
        return;
    }
    ui.collapsing("Download a host backup", |ui| {
        ui.label("A ZIP can contain private settings and player data. Choose a new file in a private folder.");
        let name = &mut state.selected;
        egui::ComboBox::from_id_salt(("host-zip", &host, profile))
            .selected_text(if name.is_empty() { "Choose an archive" } else { name.as_str() })
            .show_ui(ui, |ui| {
                for file in rows.iter().filter(eligible).filter_map(|row| row["fileName"].as_str()) {
                    ui.selectable_value(name, file.to_owned(), file);
                }
            });
        if let Some(row) = rows.iter().filter(eligible).find(|r| r["fileName"] == *name) {
            if ui.button("Save ZIP as…").clicked()
                && dialogs::start_pick(ui.ctx(), key, Box::new(|| picker().set_file_name("world-backup.zip").save_file()))
            {
                state.picking = Some((host.clone(), profile.into(), row.clone()));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn another_profile_cannot_inherit_a_download_or_its_result() {
        let mut panel = Panel::default();
        panel.select_profile("host", "a");
        panel.selected = "old.zip".into();
        panel.result = Some(Ok(()));
        panel.select_profile("host", "a");
        assert_eq!(panel.selected, "old.zip");
        panel.select_profile("host", "b");
        assert!(panel.selected.is_empty() && panel.result.is_none());
    }

    #[test]
    fn cancelling_before_the_final_reply_discards_the_partial_zip() {
        let dir = crate::paths::TestDir::new("cancel-host-download");
        std::fs::create_dir(&dir).unwrap();
        let ticket = format!("20.{}", "a".repeat(64));
        let next = format!("21.{}", "b".repeat(64));
        let row = json!({"fileName":"world.zip","sizeBytes":4,"verified":true,"owner":"this_server",
            "ownerEndpoint":"p","incomplete":false,"downloadTicket":ticket});
        let dest = dir.join("local.zip");
        let download = Download::new("host", "p", &row, &dest).unwrap();
        let (send, requests) = mpsc::channel();
        let cancel = AtomicBool::new(false);
        let written = AtomicU64::new(0);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| save(download, "/download".into(), send, &cancel, &written));
            for offset in [0, 2] {
                let Command::Download { body, reply, .. } = requests.recv_timeout(Duration::from_secs(5)).unwrap() else {
                    panic!("expected one download request per chunk")
                };
                assert_eq!(body["offset"], offset);
                assert_eq!(body["ticket"], if offset == 0 { ticket.as_str() } else { next.as_str() });
                assert_eq!(written.load(Ordering::Acquire), offset);
                assert!(!dest.exists());
                if offset == 2 {
                    cancel.store(true, Ordering::Release);
                }
                let chunk = json!({"hostId":"host","profileId":"p","fileName":"world.zip","sizeBytes":4,
                    "offset":offset,"data":"504b","sha256":crate::host::sha256_hex(b"PK"),
                    "ticketDigest":crate::host::canonical_digest(&body["ticket"]),
                    "nextTicket":(offset == 0).then_some(&next)});
                reply.send(Ok(chunk)).unwrap();
            }
            assert_eq!(worker.join().unwrap().unwrap_err(), "Download cancelled.");
        });
        assert_eq!(written.load(Ordering::Acquire), 2);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn downloads_need_explicit_grant_and_bound_list() {
        let mut body = json!({"hostId":"h","profileId":"p","backups":[]});
        assert!(offered(&body, "h", "p").is_none());
        body["backupGrants"] = json!({"download":true});
        assert!(offered(&body, "h", "p").is_some());
        assert!(offered(&body, "other", "p").is_none());
        assert!(offered(&body, "h", "other").is_none());
    }
}
