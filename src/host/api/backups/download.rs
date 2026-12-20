//! A listing grants the first read of one owned archive. Each receipt authorizes
//! just the next offset for the same key and file revision. No long-lived file
//! handles, archive bytes in the audit log, or abandoned staging on the host.
use super::*;
use std::io::{Read, Seek, SeekFrom};

const CHUNK: u64 = 384 * 1024;
const WINDOW_MS: i64 = 600_000;

fn changed() -> HostError {
    error(
        ErrorCode::RevisionConflict,
        "The backup changed or the download expired. Refresh the backup list.",
    )
}

fn open(server: &Server, path: &Path) -> io::Result<(fs::File, backup::ArchiveStamp)> {
    crate::paths::ensure_inside(path, backup::listing_base(server))?;
    if crate::paths::is_linked_file(path)? {
        return Err(io::Error::other("Linked archive"));
    }
    let file = crate::ini::open_for_verification(path)?;
    let stamp = backup::ArchiveStamp::read(&file)?;
    Ok((file, stamp))
}

impl HostApi<'_> {
    fn ticket(&self, caller: &Caller, server: &Server, name: &str, stamp: &backup::ArchiveStamp, offset: u64, until: i64) -> String {
        let input = json!([
            "archive-download-v1",
            self.host_id,
            caller.kind,
            caller.id,
            server.endpoint,
            server.map,
            server.folder,
            server.backup_dir,
            name,
            stamp,
            offset,
            until
        ])
        .to_string();
        let mut mac = ring::hmac::Context::with_key(&self.revision_key);
        #[cfg(target_os = "linux")]
        if let Some(key) = &caller.operator {
            key.bind_ticket(&mut mac);
        }
        mac.update(input.as_bytes());
        let signature = mac.sign();
        format!("{until}.{}", crate::secure::to_hex(signature.as_ref()))
    }

    pub(super) fn download_listing(
        &self,
        caller: &Caller,
        server: &Server,
        path: &Path,
        size: u64,
    ) -> io::Result<(Option<String>, Option<String>)> {
        // Bind the owner displayed in this row and the ticket to the same open ZIP.
        let (file, stamp) = open(server, path)?;
        let archive = backup::checked_zip(file)?;
        let owner = backup::owner_of(archive.comment()).map(str::to_owned);
        let file = archive.into_inner();
        if size == 0 || file.metadata()?.len() != size || backup::ArchiveStamp::read(&file)? != stamp {
            return Err(io::Error::other("The backup changed while listing it"));
        }
        let ticket = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|_| owner.as_deref() == Some(server.endpoint.as_str()))
            .and_then(|name| validate_backup_filename(name).ok())
            .map(|name| self.ticket(caller, server, name, &stamp, 0, self.clock.now_ms().saturating_add(WINDOW_MS)));
        Ok((owner, ticket))
    }

    pub(in crate::host::api) fn download_backup(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        if caller.tool_controls || !caller.allows_backup_route(Route::DownloadBackup(&id)) {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Downloading archives requires a dedicated operator grant.",
            ));
        }
        let input = Input::read(body, &["hostId", "fileName", "ticket", "offset"], &[])?;
        self.check_host(&input)?;
        let name = validate_backup_filename(input.text("fileName")?)?;
        let ticket = input.text("ticket")?;
        let offset = input.0["offset"]
            .as_u64()
            .ok_or_else(|| invalid_field("offset", "Expected a byte offset"))?;
        let until = ticket
            .split_once('.')
            .and_then(|(s, _)| s.parse::<i64>().ok())
            .ok_or_else(changed)?;
        if !(1..=WINDOW_MS).contains(&until.saturating_sub(self.clock.now_ms())) {
            return Err(changed());
        }
        let current = || {
            let (index, _) = profiles::find(engine, &id)?;
            engine
                .backup_profile(index, &id)
                .map_err(|why| error(ErrorCode::OperationRefused, why))
        };
        let server = current()?;
        let path = server.backups_dir().join(name);
        let (mut file, stamp) = open(&server, &path).map_err(|_| no_archive())?;
        let expected = self.ticket(caller, &server, name, &stamp, offset, until);
        if !crate::web::same(expected.as_bytes(), ticket.as_bytes()) {
            return Err(changed());
        }
        let size = file.metadata().map_err(|_| no_archive())?.len();
        if offset >= size {
            return Err(changed());
        }
        let mut bytes = vec![0; (size - offset).min(CHUNK) as usize];
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(|_| {
                error(
                    ErrorCode::OperationRefused,
                    "The archive read was interrupted. Check storage and refresh the list.",
                )
            })?;
        if open(&server, &path).map_err(|_| no_archive())?.1 != stamp || self.clock.now_ms() >= until {
            return Err(changed());
        }
        recheck_location(&server, &current()?)?;
        self.recheck_backup_operator(caller)?;
        if offset == 0 {
            // Record the release of access, not a claim that the client saved the file.
            let mut event = self.request_event(&canonical_digest(&json!(ticket)), caller);
            event.operation = "backup_download_access".into();
            event.profile_id = Some(id.clone());
            event.target = Some(canonical_digest(&json!(name)));
            let mut state = lock(&self.state);
            state.audit_start(self.clock.as_ref(), &event, MutationPolicy::Privileged)?;
            state.audit_result(self.clock.as_ref(), &event, AuditOutcome::Succeeded);
        }
        let next = offset + bytes.len() as u64;
        let continuation =
            (next < size).then(|| self.ticket(caller, &server, name, &stamp, next, self.clock.now_ms().saturating_add(WINDOW_MS)));
        Ok((
            OK,
            json!({"profileId":id, "fileName":name, "sizeBytes":size, "offset":offset,
            "ticketDigest":canonical_digest(&json!(ticket)), "nextTicket":continuation,
            "data":crate::secure::to_hex(&bytes), "sha256":crate::host::sha256_hex(&bytes)}),
        ))
    }
}
