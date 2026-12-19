//! Only release-reviewed pins can grant trust. Neither a URL from a DLL nor a
//! checksum served beside an asset can add an entry here.
use std::{
    io::Read,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Release {
    pub version: String,
    pub sha256: String,
    pub url: String,
    name: String,
    size: u64,
    asset_id: u64,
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
            || now >= self.expires
        {
            return Err("This catalogue entry is incomplete or expired. Check for a Hub update.".into());
        }
        Ok(Release {
            name: self.name.into(),
            version: self.version.into(),
            asset_id: self.asset_id,
            size: self.size,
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
pub(crate) fn qualified(name: &str) -> bool {
    check(name).is_ok()
}

fn verified_copy(release: &Release, mut source: impl Read) -> Result<PathBuf, String> {
    let path = std::env::temp_dir().join(format!("hub-plugin-{}.zip", crate::config::new_id()));
    let mut file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
    let copied = crate::hashing::copy_hashed(&mut source, &mut file, release.size, |_| {});
    drop(file);
    if !matches!(copied,Ok((ref hash,size)) if *hash==release.sha256 && size==release.size) {
        let _ = std::fs::remove_file(&path);
        return Err("The package does not match the reviewed size and checksum. Installation blocked.".into());
    }
    Ok(path)
}
pub(crate) fn download(release: &Release) -> Result<PathBuf, String> {
    if &check(&release.name)? != release {
        return Err("The approved release changed. Check again.".into());
    }
    let mut response = crate::net::asset_get_with(
        &release.url,
        |host| {
            matches!(
                host,
                "api.github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
            )
        },
        Duration::from_secs(120),
        crate::net::AssetRequest::ReleaseAsset,
    )?;
    let path = verified_copy(release, response.body_mut().with_config().limit(release.size + 1).reader())?;
    let valid = crate::plugins::inspect_zip(&path).is_ok_and(|p| {
        p.name.eq_ignore_ascii_case(&release.name) && p.version == release.version.trim_start_matches('v') && p.sha256 == release.sha256
    });
    if !valid {
        let _ = std::fs::remove_file(&path);
        return Err("The plugin identity or version differs from the catalogue.".into());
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

    #[test]
    fn expiry_identity_and_bytes_are_pinned() {
        let pin = Pin {
            name: "Test",
            repository: "Test/Plugin",
            asset: "Example.zip",
            asset_id: 3,
            version: "1.0",
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            expires: 100,
            evidence: "fixture",
        };
        assert!(pin.release(100).is_err());
        let r = pin.release(99).unwrap();
        assert_eq!(r.url, "https://api.github.com/repos/Test/Plugin/releases/assets/3");
        assert!(download(&r).is_err());
        assert!(verified_copy(&r, &b"xyz"[..]).is_err());
        assert!(verified_copy(&r, &b"abcx"[..]).is_err());
        let p = verified_copy(&r, &b"abc"[..]).unwrap();
        std::fs::remove_file(p).unwrap();
    }
}
