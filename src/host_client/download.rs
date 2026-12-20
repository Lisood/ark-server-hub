//! Receive only a complete, ordered series for the selected host listing.
//! A partial ZIP never appears at the chosen destination.
use crate::{backup, host, paths, secure};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub struct Download {
    host: String,
    profile: String,
    name: String,
    size: u64,
    ticket: String,
    offset: u64,
    file: Option<fs::File>,
    identity: paths::FileId,
    staging: PathBuf,
    destination: PathBuf,
}

fn invalid() -> io::Error {
    io::Error::other("The host returned a different or incomplete backup. Refresh the list and try again.")
}

impl Download {
    pub fn new(host: &str, profile: &str, row: &Value, destination: &Path) -> io::Result<Self> {
        if host.is_empty()
            || profile.is_empty()
            || row["verified"] != true
            || row["owner"] != "this_server"
            || row["ownerEndpoint"] != profile
            || row["incomplete"] != false
        {
            return Err(invalid());
        }
        let name = row["fileName"]
            .as_str()
            .filter(|n| paths::valid_transfer_component(n))
            .ok_or_else(invalid)?;
        let size = row["sizeBytes"].as_u64().filter(|n| *n > 0).ok_or_else(invalid)?;
        let ticket = row["downloadTicket"].as_str().filter(|s| valid_ticket(s)).ok_or_else(invalid)?;
        let destination = std::path::absolute(destination)?;
        let parent = destination.parent().ok_or_else(invalid)?.canonicalize()?;
        let name_on_disk = destination
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|leaf| paths::valid_transfer_component(leaf))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Choose a valid backup filename."))?;
        let destination = parent.join(name_on_disk);
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Choose a new file. The destination already exists.",
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let staging = parent.join(format!(".hub-{}.part", host::new_id(&host::SystemRandom::new())));
        let file = backup::protected_file(&staging)?;
        let identity = paths::FileId::of(&file)?;
        Ok(Self {
            host: host.into(),
            profile: profile.into(),
            name: name.into(),
            size,
            ticket: ticket.into(),
            offset: 0,
            file: Some(file),
            identity,
            staging,
            destination,
        })
    }

    pub fn request(&self) -> Value {
        json!({"hostId":self.host,"fileName":self.name,"offset":self.offset,"ticket":self.ticket})
    }

    pub fn progress(&self) -> (u64, u64) {
        (self.offset, self.size)
    }

    /// On any failure discard this receiver and restart from a fresh listing.
    pub fn receive(&mut self, reply: &Value) -> io::Result<bool> {
        if reply["hostId"] != self.host
            || reply["profileId"] != self.profile
            || reply["fileName"] != self.name
            || reply["sizeBytes"] != self.size
            || reply["offset"] != self.offset
            || reply["ticketDigest"] != host::canonical_digest(&json!(self.ticket))
        {
            return Err(invalid());
        }
        let text = reply["data"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 768 * 1024)
            .ok_or_else(invalid)?;
        let bytes = secure::from_hex(text).ok_or_else(invalid)?;
        if reply["sha256"] != host::sha256_hex(&bytes) || bytes.len() as u64 > self.size - self.offset {
            return Err(invalid());
        }
        let end = self.offset + bytes.len() as u64;
        let next = match reply.get("nextTicket") {
            Some(Value::Null) if end == self.size => None,
            Some(Value::String(t)) if end < self.size && valid_ticket(t) && *t != self.ticket => Some(t),
            _ => return Err(invalid()),
        };
        let mut file = self.file.take().ok_or_else(invalid)?;
        file.write_all(&bytes)?;
        self.offset = end;
        if let Some(t) = next {
            self.ticket.clone_from(t);
            self.file = Some(file);
            return Ok(false);
        }
        file.sync_all()?;
        if file.metadata()?.len() != self.size {
            return Err(invalid());
        }
        drop(file);
        if !self.owns_staging() {
            return Err(invalid());
        }
        paths::rename_new(&self.staging, &self.destination)?;
        self.staging.clear();
        Ok(true)
    }

    fn owns_staging(&self) -> bool {
        crate::ini::open_regular(&self.staging)
            .and_then(|file| paths::FileId::of(&file))
            .is_ok_and(|id| id == self.identity)
    }
}

fn valid_ticket(t: &str) -> bool {
    t.split_once('.')
        .is_some_and(|(until, mac)| until.parse::<i64>().is_ok() && mac.len() == 64 && mac.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl Drop for Download {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.staging.as_os_str().is_empty() && self.owns_staging() {
            let _ = fs::remove_file(&self.staging);
        }
    }
}
