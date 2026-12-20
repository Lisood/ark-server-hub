//! Only release-reviewed pins can grant trust. Neither a URL from a DLL nor a
//! checksum served beside an asset can add an entry here.
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Release {
    pub version: String,
    pub sha256: String,
    pub url: String,
    pub size: u64,
    pub expires: u64,
    pub reviewed_source: String,
    pub release_changes: String,
    pub dependency_impact: String,
    pub migration_risk: String,
    name: String,
    asset_id: u64,
}

impl Release {
    pub(crate) fn is_expired_at(&self, now: u64) -> bool {
        now >= self.expires
    }

    pub(crate) fn is_expired(&self) -> bool {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => self.is_expired_at(elapsed.as_secs()),
            Err(_) => true,
        }
    }

    pub(crate) fn review_metadata_complete(&self) -> bool {
        !self.reviewed_source.trim().is_empty()
            && !self.release_changes.trim().is_empty()
            && !self.dependency_impact.trim().is_empty()
            && !self.migration_risk.trim().is_empty()
            && self.size > 0
            && self.size <= (256 << 20)
            && allow_digest(&self.sha256).is_ok()
    }

    pub(crate) fn expiry_label(&self) -> String {
        i64::try_from(self.expires)
            .ok()
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| format!("Unix timestamp {}", self.expires))
    }

    #[cfg(test)]
    pub(crate) fn test_fixture(name: &str, version: &str, size: u64, sha256: String, expires: u64) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            sha256,
            url: format!("https://api.github.com/repos/Test/{name}/releases/assets/1"),
            size,
            expires,
            reviewed_source: format!("Test/{name} GitHub release v{version}"),
            release_changes: "Fixes startup validation and keeps existing settings intact.".into(),
            dependency_impact: "No new dependencies; keeps current Permissions compatibility.".into(),
            migration_risk: "Low: settings remain compatible; keep an external database backup.".into(),
            asset_id: 1,
        }
    }
}

struct Pin {
    name: &'static str,
    repository: &'static str,
    version: &'static str,
    asset: &'static str,
    asset_id: u64,
    size: u64,
    sha256: &'static str,
    expires: u64,
    evidence: &'static str,
    reviewed_source: &'static str,
    release_changes: &'static str,
    dependency_impact: &'static str,
    migration_risk: &'static str,
}
// Stable channel, newest reviewed release first. Add only after verifying
// publisher identity, package layout and independent digest evidence.
const PINS: &[Pin] = &[];
const DENIED: &[&str] = &[];

// Project metadata is advisory only. This list cannot supply a package URL,
// checksum or Release. Never build requests from a local PluginInfo.json.
pub(crate) struct Source {
    pub name: &'static str,
    pub releases: &'static str,
    metadata: &'static str,
    full_name: &'static str,
}

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "ArkShop",
        full_name: "Ark:SA ArkShop",
        metadata: "https://raw.githubusercontent.com/ArkServerApi/ASA-Plugins/master/ArkShop/Configs/PluginInfo.json",
        releases: "https://forum.ark-server-api.com/resources/asa-arkshop.34/",
    },
    Source {
        name: "Permissions",
        full_name: "Ark:SA Permissions",
        metadata: "https://raw.githubusercontent.com/ArkServerApi/ASA-Plugins/master/Permissions/Configs/PluginInfo.json",
        releases: "https://forum.ark-server-api.com/resources/asa-permissions.33/",
    },
];
const INFO_LIMIT: u64 = 16 * 1024;

pub(crate) fn source(name: &str) -> Option<&'static Source> {
    SOURCES.iter().find(|src| src.name.eq_ignore_ascii_case(name))
}

// These two projects use numeric plugin versions. 2.11 is lower than 2.9.
// Avoid guessing how a different plugin orders dotted or prerelease labels.
fn version_number(text: &str) -> Option<f32> {
    let text = text.trim();
    let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let (whole, decimal) = text.split_once('.').unwrap_or((text, "0"));
    if text.len() > 32 || !digits(whole) || !digits(decimal) {
        return None;
    }
    text.parse::<f32>().ok().filter(|n| n.is_finite() && *n > 0.)
}

pub(crate) fn newer_advisory(installed: &str, available: &str) -> bool {
    version_number(installed)
        .zip(version_number(available))
        .is_some_and(|(local, remote)| remote > local)
}

/// A local package may use an unfamiliar version scheme. Never treat that as
/// proof that its database reader is at least as new as the installed one.
pub(crate) fn may_downgrade(installed: &str, proposed: &str) -> bool {
    installed != proposed
        && version_number(installed)
            .zip(version_number(proposed))
            .is_none_or(|(old, new)| new < old)
}

impl Source {
    fn parse(&self, body: impl Read) -> Result<String, String> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Info {
            full_name: String,
            version: serde_json::Number,
        }
        const INVALID: &str = "Unexpected project metadata. Check the official release page.";
        let mut data = Vec::new();
        body.take(INFO_LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|_| "Could not read the project metadata.")?;
        if data.len() as u64 > INFO_LIMIT {
            return Err(INVALID.into());
        }
        let info: Info = serde_json::from_slice(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data)).map_err(|_| INVALID)?;
        let version = info.version.to_string();
        if info.full_name != self.full_name || version_number(&version).is_none() {
            return Err(INVALID.into());
        }
        Ok(version)
    }

    fn advisory(&self, previous: Option<&ProjectVersion>) -> Result<ProjectVersion, String> {
        let tag = previous.and_then(|p| p.etag.as_deref());
        let mut response = crate::net::asset_get_with(
            self.metadata,
            |host| host == "raw.githubusercontent.com",
            Duration::from_secs(8),
            crate::net::AssetRequest::Project(tag),
        )
        .map_err(|_| "Could not reach the project on GitHub. Try again or check the official release page.")?;
        if response.status().as_u16() == 304 {
            return previous
                .cloned()
                .ok_or_else(|| "No previous project version. Refresh the list.".into());
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|tag| tag.to_str().ok())
            .filter(|tag| tag.len() <= 256 && !tag.is_empty())
            .map(str::to_owned);
        Ok(ProjectVersion {
            version: self.parse(response.body_mut().with_config().limit(INFO_LIMIT + 1).reader())?,
            etag,
        })
    }

    /// Only called by background workers. Serialize requests for one public
    /// source across simultaneous views, without locking the editor or inventory.
    pub(crate) fn project(&self, manual: bool) -> Result<String, String> {
        use std::sync::{Arc, Mutex, OnceLock};
        type Sources = std::collections::BTreeMap<&'static str, Arc<Mutex<Cache>>>;
        static CACHE: OnceLock<Mutex<Sources>> = OnceLock::new();
        let cache = CACHE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(self.metadata)
            .or_default()
            .clone();
        let mut entry = cache.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if entry.retry.is_some_and(|retry| retry > now) {
            if entry.failures != 0 {
                return Err("GitHub check paused after a failed request. Try again later.".into());
            }
            if !manual {
                if let Some(previous) = &entry.previous {
                    return Ok(previous.version.clone());
                }
            }
        }
        let result = self.advisory(entry.previous.as_ref());
        entry.record(result, std::time::Instant::now())
    }
}

#[derive(Clone)]
struct ProjectVersion {
    version: String,
    etag: Option<String>,
}

#[derive(Default)]
struct Cache {
    previous: Option<ProjectVersion>,
    retry: Option<std::time::Instant>,
    failures: u32,
}

impl Cache {
    fn record(&mut self, result: Result<ProjectVersion, String>, now: std::time::Instant) -> Result<String, String> {
        match result {
            Ok(version) => {
                self.failures = 0;
                self.retry = Some(now + Duration::from_secs(3600));
                self.previous = Some(version.clone());
                Ok(version.version)
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                let wait = 60 << self.failures.saturating_sub(1).min(6);
                self.retry = Some(now + Duration::from_secs(wait));
                Err(format!("{error} Retry in {} min.", wait / 60))
            }
        }
    }
}

pub(crate) fn allow_digest(digest: &str) -> Result<(), String> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) || DENIED.iter().any(|d| d.eq_ignore_ascii_case(digest)) {
        return Err("Invalid or revoked package checksum. Choose a different release.".into());
    }
    Ok(())
}

impl Pin {
    fn release(&self, now: u64) -> Result<Release, String> {
        allow_digest(self.sha256)?;
        let safe = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c));
        if !self
            .repository
            .split_once('/')
            .is_some_and(|(owner, repo)| safe(owner) && safe(repo))
            || !safe(self.asset)
            || !self.asset.ends_with(".zip")
            || !safe(self.version)
            || self.asset_id == 0
            || self.size == 0
            || self.size > 256 << 20
            || self.evidence.trim().is_empty()
            || self.reviewed_source.trim().is_empty()
            || self.release_changes.trim().is_empty()
            || self.dependency_impact.trim().is_empty()
            || self.migration_risk.trim().is_empty()
            || now >= self.expires
        {
            return Err("This catalogue entry is incomplete or expired. Check for a Hub update.".into());
        }
        Ok(Release {
            name: self.name.into(),
            version: self.version.into(),
            asset_id: self.asset_id,
            size: self.size,
            expires: self.expires,
            reviewed_source: self.reviewed_source.trim().into(),
            release_changes: self.release_changes.trim().into(),
            dependency_impact: self.dependency_impact.trim().into(),
            migration_risk: self.migration_risk.trim().into(),
            sha256: self.sha256.into(),
            url: format!("https://api.github.com/repos/{}/releases/assets/{}", self.repository, self.asset_id),
        })
    }
}
pub(crate) fn check(name: &str) -> Result<Release, String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    PINS.iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .ok_or("No independently verified package for this plugin. Review a local ZIP instead.")?
        .release(now)
}
/// The compiled catalogue cannot change in a running Hub, but its approval can expire during shutdown.
pub(crate) fn recheck_approval(release: &Release) -> Result<(), String> {
    if &check(&release.name)? != release {
        return Err("The approved release changed. Check again.".into());
    }
    Ok(())
}

pub(crate) fn qualified(name: &str) -> bool {
    check(name).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DownloadError {
    Cancelled,
    Failed(String),
}

struct CancellableRead<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for CancellableRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("download cancelled"));
        }
        let read = self.inner.read(buf)?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("download cancelled"));
        }
        Ok(read)
    }
}

fn remove_temp(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn verified_copy_to(path: &Path, release: &Release, source: impl Read, cancel: &AtomicBool) -> Result<(), DownloadError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DownloadError::Cancelled);
    }
    let mut file = std::fs::File::create_new(path).map_err(|e| DownloadError::Failed(e.to_string()))?;
    let mut reader = CancellableRead { inner: source, cancel };
    let copied = crate::hashing::copy_hashed(&mut reader, &mut file, release.size, |_| {});
    drop(file);
    if cancel.load(Ordering::Relaxed) {
        remove_temp(path);
        return Err(DownloadError::Cancelled);
    }
    let reason = match copied {
        Ok((hash, size)) if hash.eq_ignore_ascii_case(&release.sha256) && size == release.size => return Ok(()),
        Ok(_) => "The package does not match the reviewed size and checksum. Installation blocked.",
        Err(crate::hashing::CopyError::Read(..)) => "The download was interrupted. Check the connection and try again.",
        Err(crate::hashing::CopyError::Write(_)) => "Could not save the download. Check free space in the temporary folder.",
    };
    remove_temp(path);
    Err(DownloadError::Failed(reason.into()))
}

fn verified_copy(release: &Release, source: impl Read, cancel: &AtomicBool) -> Result<PathBuf, DownloadError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DownloadError::Cancelled);
    }
    let path = std::env::temp_dir().join(format!("hub-plugin-{}.zip", crate::config::new_id()));
    verified_copy_to(&path, release, source, cancel)?;
    Ok(path)
}

pub(crate) fn stage_reader(release: &Release, source: impl Read, cancel: &AtomicBool) -> Result<PathBuf, DownloadError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DownloadError::Cancelled);
    }
    if !release.review_metadata_complete() || release.is_expired() {
        return Err(DownloadError::Failed(
            "This catalogue entry is incomplete or expired. Check for a Hub update.".into(),
        ));
    }
    let path = verified_copy(release, source.take(release.size.saturating_add(1)), cancel)?;
    if cancel.load(Ordering::Relaxed) {
        remove_temp(&path);
        return Err(DownloadError::Cancelled);
    }
    let valid = crate::plugins::inspect_zip(&path).is_ok_and(|p| {
        p.name.eq_ignore_ascii_case(&release.name)
            && p.version == release.version.trim_start_matches('v')
            && p.sha256.eq_ignore_ascii_case(&release.sha256)
    });
    if cancel.load(Ordering::Relaxed) {
        remove_temp(&path);
        return Err(DownloadError::Cancelled);
    }
    if !valid {
        remove_temp(&path);
        return Err(DownloadError::Failed(
            "The plugin identity or version differs from the catalogue.".into(),
        ));
    }
    if release.is_expired() {
        remove_temp(&path);
        return Err(DownloadError::Failed(
            "This catalogue entry expired before the package was accepted. Check for a Hub update.".into(),
        ));
    }
    Ok(path)
}

pub(crate) fn download(release: &Release, cancel: &AtomicBool) -> Result<PathBuf, DownloadError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DownloadError::Cancelled);
    }
    recheck_approval(release).map_err(DownloadError::Failed)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(DownloadError::Cancelled);
    }
    let mut response = match crate::net::asset_get_with(
        &release.url,
        |host| {
            matches!(
                host,
                "api.github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
            )
        },
        Duration::from_secs(120),
        crate::net::AssetRequest::ReleaseAsset,
    ) {
        Ok(response) => response,
        Err(_) if cancel.load(Ordering::Relaxed) => return Err(DownloadError::Cancelled),
        Err(error) => return Err(DownloadError::Failed(error)),
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(DownloadError::Cancelled);
    }
    let path = stage_reader(
        release,
        response.body_mut().with_config().limit(release.size.saturating_add(1)).reader(),
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        remove_temp(&path);
        return Err(DownloadError::Cancelled);
    }
    let current = match check(&release.name) {
        Ok(current) => current,
        Err(error) => {
            remove_temp(&path);
            return Err(DownloadError::Failed(error));
        }
    };
    if &current != release {
        remove_temp(&path);
        return Err(DownloadError::Failed("The approved release changed. Check again.".into()));
    }
    Ok(path)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn official_metadata_is_bounded_and_cannot_supply_a_package() {
        let shop = source("arkshop").unwrap();
        let permissions = source("PERMISSIONS").unwrap();
        assert!(source("ArkShop/../Permissions").is_none());
        assert!(source("ArkShopPlus").is_none());
        for src in SOURCES {
            assert_eq!(
                src.metadata,
                format!(
                    "https://raw.githubusercontent.com/ArkServerApi/ASA-Plugins/master/{}/Configs/PluginInfo.json",
                    src.name
                )
            );
            assert!(src.releases.starts_with("https://forum.ark-server-api.com/resources/asa-"));
        }
        let json = br#"{"FullName":"Ark:SA ArkShop","Version":1.82,"DownloadUrl":"https://invalid.example/unsafe.zip"}"#;
        assert_eq!(shop.parse(&json[..]).unwrap(), "1.82");
        assert!(permissions.parse(&json[..]).is_err());
        let mut large = json.to_vec();
        large.resize(INFO_LIMIT as usize, b' ');
        assert!(shop.parse(large.as_slice()).is_ok());
        large.push(b' ');
        assert!(shop.parse(large.as_slice()).is_err());
        for bad in ["0", "-1", "null", "1e99", "\"1.2\"", "1,\"Version\":2", "[]"] {
            let body = format!(r#"{{"FullName":"Ark:SA Permissions","Version":{bad}}}"#);
            assert!(permissions.parse(body.as_bytes()).is_err());
        }
    }

    #[test]
    fn source_versions_compare_like_plugin_numbers() {
        assert!(may_downgrade("1.2.3", "1.2.1"));
        assert!(may_downgrade("3.0", "v2.1"));
        assert!(!may_downgrade("v2.1", "3.0"));
        assert!(!may_downgrade("1.2.3", "1.2.3"));
        assert!(newer_advisory("1.1", "1.2"));
        assert!(newer_advisory("v2.11", "2.9"));
        assert!(!newer_advisory("2.9", "2.11"));
        assert!(!newer_advisory("1.2", "1.20"));
        for unknown in ["", "1.1.0", "1.2-test", "NaN", "inf", "-1", "1e3"] {
            assert!(!newer_advisory(unknown, "1.82"));
            assert!(!newer_advisory("1.82", unknown));
        }
    }

    #[test]
    #[ignore = "requests the two public project metadata files on GitHub"]
    fn official_source_metadata_live() {
        for src in SOURCES {
            let current = src.advisory(None).unwrap();
            assert!(version_number(&current.version).is_some());
            let refreshed = src.advisory(Some(&current)).unwrap();
            assert_eq!(current.version, refreshed.version);
            let url = src.metadata.replace("PluginInfo.json", "config.json");
            let mut response = crate::net::asset_get(&url, |h| h == "raw.githubusercontent.com", Duration::from_secs(12)).unwrap();
            let settings = response.body_mut().with_config().limit(4 << 20).read_to_string().unwrap();
            let schema = crate::plugin_schema::lookup(src.name, src.full_name, &current.version, "config.json")
                .expect("Publisher version changed. Review its settings contract.");
            let text = settings.trim_start_matches('\u{feff}');
            schema.validate(text).unwrap();
            let same = crate::plugin_merge::propose(text, text, text).unwrap();
            assert!(same.applied.is_empty() && same.conflicts.is_empty() && same.text == text);
        }
    }

    #[test]
    fn failed_project_checks_never_replace_success_or_claim_an_update() {
        let mut cache = Cache::default();
        let now = std::time::Instant::now();
        let version = || ProjectVersion {
            version: "1.82".into(),
            etag: Some("test".into()),
        };
        cache.record(Ok(version()), now).unwrap();
        for attempt in 0..12 {
            assert!(cache.record(Err("offline".into()), now).is_err());
            assert_eq!(cache.retry.unwrap() - now, Duration::from_secs(60 << attempt.min(6)));
            assert_eq!(cache.previous.as_ref().unwrap().version, "1.82");
        }
        cache.record(Ok(version()), now).unwrap();
        assert_eq!(cache.failures, 0);
    }

    fn sample_pin() -> Pin {
        Pin {
            name: "Test",
            repository: "Test/Plugin",
            asset: "Example.zip",
            asset_id: 3,
            version: "1.0",
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            expires: 100,
            evidence: "fixture",
            reviewed_source: "Test/Plugin GitHub release v1.0",
            release_changes: "Fixes startup ordering.",
            dependency_impact: "No new dependencies.",
            migration_risk: "Low: no config schema changes.",
        }
    }

    #[test]
    fn expiry_identity_and_bytes_are_pinned() {
        assert!(PINS.is_empty() && DENIED.is_empty());
        let pin = sample_pin();
        assert!(pin.release(100).is_err());
        let r = pin.release(99).unwrap();
        assert_eq!(r.url, "https://api.github.com/repos/Test/Plugin/releases/assets/3");
        assert_eq!(r.size, 3);
        assert_eq!(r.expires, 100);
        assert_eq!(r.reviewed_source, "Test/Plugin GitHub release v1.0");
        assert_eq!(r.release_changes, "Fixes startup ordering.");
        assert_eq!(r.dependency_impact, "No new dependencies.");
        assert_eq!(r.migration_risk, "Low: no config schema changes.");
        let cancel = AtomicBool::new(false);
        assert!(download(&r, &cancel).is_err());
        assert!(verified_copy(&r, &b"xyz"[..], &cancel).is_err());
        assert!(verified_copy(&r, &b"abcx"[..], &cancel).is_err());
        let p = verified_copy(&r, &b"abc"[..], &cancel).unwrap();
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn pin_requires_reviewed_source_changes_dependencies_and_migration_risk() {
        assert!(PINS.is_empty() && DENIED.is_empty());
        for blank in ["", "   "] {
            let mut p = sample_pin();
            p.reviewed_source = blank;
            assert!(p.release(99).is_err());

            let mut p = sample_pin();
            p.release_changes = blank;
            assert!(p.release(99).is_err());

            let mut p = sample_pin();
            p.dependency_impact = blank;
            assert!(p.release(99).is_err());

            let mut p = sample_pin();
            p.migration_risk = blank;
            assert!(p.release(99).is_err());
        }
    }

    #[test]
    fn cancellable_transfer_and_staging_remove_temp_file_safely() {
        use std::io::Write;
        struct MidCancelReader<'a> {
            data: &'a [u8],
            pos: usize,
            cancel_after_first: bool,
            cancel: &'a AtomicBool,
            reads: usize,
        }
        impl Read for MidCancelReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let take = 1.min(buf.len()).min(self.data.len() - self.pos);
                buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                if self.cancel_after_first {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                Ok(take)
            }
        }

        let r = sample_pin().release(99).unwrap();
        let temp = || std::env::temp_dir().join(format!("hub-plugin-cancel-test-{}.zip", crate::config::new_id()));

        // Pre-cancelled transfer never creates a temp file or reads bytes.
        let path = temp();
        let cancel = AtomicBool::new(true);
        let mut pre = MidCancelReader {
            data: b"abc",
            pos: 0,
            cancel_after_first: false,
            cancel: &cancel,
            reads: 0,
        };
        assert_eq!(verified_copy_to(&path, &r, &mut pre, &cancel), Err(DownloadError::Cancelled));
        assert_eq!(pre.reads, 0);
        assert!(!path.exists());

        // Mid-transfer cancellation stops after first chunk and removes the partial temp file.
        let path = temp();
        let cancel = AtomicBool::new(false);
        let mut mid = MidCancelReader {
            data: b"abc",
            pos: 0,
            cancel_after_first: true,
            cancel: &cancel,
            reads: 0,
        };
        assert_eq!(verified_copy_to(&path, &r, &mut mid, &cancel), Err(DownloadError::Cancelled));
        assert_eq!(mid.reads, 1);
        assert!(!path.exists());

        struct InterruptedTransfer;
        impl Read for InterruptedTransfer {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::ConnectionReset.into())
            }
        }
        let path = temp();
        cancel.store(false, Ordering::Relaxed);
        assert!(matches!(verified_copy_to(&path, &r, InterruptedTransfer, &cancel),
            Err(DownloadError::Failed(msg)) if msg.contains("interrupted")));
        assert!(!path.exists());
        assert!(matches!(verified_copy_to(&path, &r, &b"wrong"[..], &cancel),
            Err(DownloadError::Failed(msg)) if msg.contains("checksum")));
        assert!(!path.exists());

        // Valid in-memory ZIP passes stage_reader when not cancelled, and fails cleanly when cancelled.
        let mut dll = vec![0u8; 90];
        dll[0..2].copy_from_slice(b"MZ");
        dll[60..64].copy_from_slice(&64u32.to_le_bytes());
        dll[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        dll[64 + 23] = 0x20;
        dll[64 + 24..64 + 26].copy_from_slice(&[0x0b, 0x02]);
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        writer.start_file("Shop/Shop.dll", opts).unwrap();
        writer.write_all(&dll).unwrap();
        writer.start_file("Shop/PluginInfo.json", opts).unwrap();
        writer
            .write_all(br#"{"FullName":"Shop","Version":2.2,"MinApiVersion":2.11}"#)
            .unwrap();
        let zip_bytes = writer.finish().unwrap().into_inner();
        let (sha256, size) = crate::hashing::sha256_of(&mut std::io::Cursor::new(&zip_bytes)).unwrap();
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3600;
        let release = Release::test_fixture("Shop", "2.2", size, sha256, future);

        let cancel = AtomicBool::new(false);
        let staged = stage_reader(&release, zip_bytes.as_slice(), &cancel).unwrap();
        assert!(staged.exists());
        std::fs::remove_file(staged).unwrap();

        let cancel = AtomicBool::new(false);
        let mid_zip = MidCancelReader {
            data: &zip_bytes,
            pos: 0,
            cancel_after_first: true,
            cancel: &cancel,
            reads: 0,
        };
        assert_eq!(stage_reader(&release, mid_zip, &cancel), Err(DownloadError::Cancelled));
    }
}
