//! Checks GitHub for newer versions of the app.

use std::cmp::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// Discovery and download use the same ceilings so the UI never offers an oversized package.
pub(crate) const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_SUMS: u64 = 1024 * 1024;
pub(crate) const MAX_SIGNATURE: u64 = 64 * 1024;
/// Include room for the notes and asset metadata of 30 multi-platform releases.
const MAX_ANSWER: u64 = 4 * 1024 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// The most release notes that are kept, so one huge release can't fill memory or the window.
const MAX_NOTES: usize = 20 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    /// The release's GitHub page, where the download is.
    pub page: String,
    /// Published with this exact offer, never looked up by version across repositories.
    pub notes: Option<Notes>,
    /// What the app can download and install in place, when the release has all of it on github.com.
    pub package: Option<Package>,
}

/// One file attached to a release.
#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    /// As GitHub states it, so a download that ends early or runs on is caught.
    pub size: u64,
}

/// The Windows archive with the checksum list and the signature that vouch for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    pub archive: Asset,
    pub sums: Asset,
    pub signature: Asset,
}

/// Whether `candidate` is a strictly newer version than `current`. Anything that isn't a version is not.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub fn newer(candidate: &str, current: &str) -> bool {
    matches!((version(candidate), version(current)), (Some(a), Some(b)) if a > b)
}

/// Repository names ignore case, but tags and filenames don't. The only character
/// in a semantic version GitHub might percent-encode in a path segment is '+'.
fn release_link(url: &str, project: &str, path: &str) -> bool {
    let base = format!("https://github.com/{project}/releases/");
    url.get(..base.len()).is_some_and(|s| s.eq_ignore_ascii_case(&base))
        && url[base.len()..].replace("%2B", "+").replace("%2b", "+") == path
}

/// Each file must be listed exactly once and belong to this repository and tag.
fn package(release: &serde_json::Value, project: &str, tag: &str, version: &str) -> Option<Package> {
    let assets = release["assets"].as_array()?;
    let asset = |name: &str, limit: u64| {
        let mut named = assets.iter().filter(|a| a["name"].as_str() == Some(name));
        let (Some(found), None) = (named.next(), named.next()) else {
            return None;
        };
        let url = found["browser_download_url"].as_str()?;
        if !release_link(url, project, &format!("download/{tag}/{name}")) || found.get("state").is_some_and(|s| s != "uploaded") {
            return None;
        }
        Some(Asset {
            name: name.to_string(),
            url: url.to_string(),
            size: found["size"].as_u64().filter(|&size| size > 0 && size <= limit)?,
        })
    };
    Some(Package {
        archive: asset(&format!("ark-server-hub-{version}.zip"), MAX_ARCHIVE)?,
        sums: asset("SHA256SUMS.txt", MAX_SUMS)?,
        signature: asset("SHA256SUMS.txt.minisig", MAX_SIGNATURE)?,
    })
}

/// `owner/name` from what the person typed: `owner/name`, or a github.com link to it.
pub fn project(text: &str) -> Option<String> {
    let t = text.trim().trim_end_matches('/');
    let address = t.strip_prefix("https://").or_else(|| t.strip_prefix("http://"));
    let t = address.unwrap_or(t);
    let github = t.strip_prefix("www.").unwrap_or(t).strip_prefix("github.com/");
    let t = match github {
        Some(repo) => repo
            .strip_suffix("/releases/latest")
            .or_else(|| repo.strip_suffix("/releases"))
            .unwrap_or(repo),
        None if address.is_some() => return None,
        None => t,
    };
    let t = t.strip_suffix(".git").unwrap_or(t);
    let mut parts = t.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let ok = |s: &str| !matches!(s, "" | "." | "..") && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    (parts.next().is_none() && owner.len() <= 39 && name.len() <= 100 && ok(owner) && ok(name)).then(|| format!("{owner}/{name}"))
}

/// What a release says about itself, for the "What's new" window.
#[derive(Clone, Debug, PartialEq)]
pub struct Notes {
    /// The release's title on GitHub, which may be empty or just the tag.
    pub name: String,
    /// Plain text. GitHub writes it in Markdown, and it is shown as it comes.
    pub body: String,
}

/// The notes cut to `MAX_NOTES` bytes at a whole character, with Windows line breaks made plain.
fn cap_notes(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.len() <= MAX_NOTES {
        return text.to_string();
    }
    let end = text.floor_char_boundary(MAX_NOTES);
    format!("{}\n\nThe rest is on the release page.", text[..end].trim_end())
}

/// A strict semantic version, compared by precedence.
#[derive(Debug, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    /// The part after `-`. A version with one is a test release.
    pre: Vec<String>,
}

fn version(tag: &str) -> Option<Version> {
    // Trim the tag's v prefix before checking for a strict semantic version.
    // Build metadata must be well formed and does not affect precedence.
    let t = tag.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t);
    let (t, build) = t.split_once('+').map_or((t, None), |(t, b)| (t, Some(b)));
    let (core, pre) = t.split_once('-').map_or((t, None), |(c, p)| (c, Some(p)));
    let digits = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let number = |n: &str| (digits(n) && (n == "0" || !n.starts_with('0'))).then(|| n.parse().ok()).flatten();
    let numbers: Vec<u64> = core.split('.').map(number).collect::<Option<_>>()?;
    let [major, minor, patch] = numbers[..] else { return None };
    let pre: Vec<String> = pre.map_or_else(Vec::new, |p| p.split('.').map(str::to_string).collect());
    let word = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    // A number in the test part can't start with 0 either.
    if pre
        .iter()
        .any(|id| !word(id) || (digits(id) && id.len() > 1 && id.starts_with('0')))
        || build.is_some_and(|b| !b.split('.').all(word))
    {
        return None;
    }
    Some(Version {
        core: [major, minor, patch],
        pre,
    })
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A full release is newer than a test release of the same number.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        // Numbers compare by length, then digits, so none can overflow.
                        let number = |id: &str| id.bytes().all(|c| c.is_ascii_digit());
                        let order = match (number(a), number(b)) {
                            (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
                            (true, false) => Ordering::Less,
                            (false, true) => Ordering::Greater,
                            _ => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn eligible_version(release: &serde_json::Value, test_releases: bool) -> Option<Version> {
    let tag = release["tag_name"].as_str()?;
    if tag.len() > 255 || tag.trim() != tag {
        return None;
    }
    let version = version(tag)?;
    (!release["draft"].as_bool().unwrap_or(false)
        && (test_releases || (version.pre.is_empty() && !release["prerelease"].as_bool().unwrap_or(false))))
    .then_some(version)
}

/// A partial upload or a Linux-only release must not hide an available Windows update.
/// When nothing can install in place, still offer the newest eligible release page.
fn prefers_windows(project: &str) -> bool {
    cfg!(windows) && project.eq_ignore_ascii_case(crate::config::UPDATE_PROJECT)
}

/// The best eligible release with a download and its own notes.
pub(crate) fn find(releases: &serde_json::Value, current: &str, test_releases: bool, project: &str) -> Option<Release> {
    let current = version(current)?;
    let (_, release, package) = releases
        .as_array()?
        .iter()
        .filter(|r| r["assets"].as_array().is_some_and(|a| !a.is_empty()))
        .filter_map(|r| {
            let candidate = eligible_version(r, test_releases)?;
            if candidate <= current {
                return None;
            }
            let tag = r["tag_name"].as_str()?;
            let number = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
            let package = package(r, project, tag, number);
            Some(((prefers_windows(project) && package.is_some(), candidate), r, package))
        })
        .max_by(|a, b| a.0.cmp(&b.0))?;
    offer(release, project, package)
}

fn offer(release: &serde_json::Value, project: &str, package: Option<Package>) -> Option<Release> {
    let tag = release["tag_name"].as_str()?;
    let page = release["html_url"]
        .as_str()
        .filter(|url| release_link(url, project, &format!("tag/{tag}")))
        .map_or_else(|| format!("https://github.com/{project}/releases"), str::to_string);
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag).to_string();
    let body = cap_notes(release["body"].as_str().unwrap_or_default());
    let notes = (!body.is_empty()).then(|| Notes {
        name: release["name"].as_str().unwrap_or_default().trim().chars().take(256).collect(),
        body,
    });
    Some(Release {
        version,
        page,
        notes,
        package,
    })
}

const PER_PAGE: usize = 30;
/// Pages of releases to read at most.
const MAX_PAGES: u32 = 4;

/// Whether the page has a release the check would consider at all.
fn has_eligible(releases: &serde_json::Value, test_releases: bool) -> bool {
    releases
        .as_array()
        .is_some_and(|list| list.iter().any(|r| eligible_version(r, test_releases).is_some()))
}

const INVALID_LIST: &str = "GitHub returned an invalid release list. Try again later.";
const TIMED_OUT: &str = "GitHub took too long to respond. Please try again.";

/// GitHub's unauthenticated quota is shared by all repositories on this connection.
static RATE_LIMIT: Mutex<Option<Instant>> = Mutex::new(None);

fn rate_message(wait: Duration) -> String {
    let minutes = wait.as_secs().div_ceil(60).max(1);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    format!("GitHub is limiting requests. Try again in about {minutes} {unit}.")
}

fn retry_after(headers: &ureq::http::HeaderMap, now: SystemTime) -> Duration {
    let seconds = |key: &str| headers.get(key)?.to_str().ok()?.parse::<u64>().ok();
    let reset = seconds("x-ratelimit-reset").filter(|_| seconds("x-ratelimit-remaining") == Some(0));
    let now = now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    let wait = seconds("retry-after").or_else(|| reset.map(|t| t.saturating_sub(now)));
    Duration::from_secs(wait.unwrap_or(60).clamp(1, 3600))
}

/// Only temporary failures warrant another automatic check before the next hour.
#[derive(Debug, PartialEq)]
pub(crate) struct CheckError {
    pub message: String,
    pub transient: bool,
}

impl From<&str> for CheckError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            transient: false,
        }
    }
}

impl From<String> for CheckError {
    fn from(message: String) -> Self {
        Self { message, transient: false }
    }
}

fn transport_error(error: &ureq::Error, message: &str) -> CheckError {
    CheckError {
        message: message.to_string(),
        transient: matches!(
            error,
            ureq::Error::ConnectionFailed | ureq::Error::HostNotFound | ureq::Error::Timeout(_) | ureq::Error::Io(_)
        ),
    }
}

/// Asks GitHub for releases. `Ok(None)` means no newer release was found.
pub fn check(source: &str, test_releases: bool) -> Result<Option<Release>, CheckError> {
    let project = project(source).ok_or("Enter a GitHub project as owner/repository.")?;
    check_with(&project, test_releases, &RATE_LIMIT, send_page)
}

fn send_page(url: &str, timeout: Duration) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    crate::net::http()
        .get(url)
        .config()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .header("User-Agent", "ark-server-hub")
        .header("Accept", "application/vnd.github+json")
        .call()
}

fn check_with(
    project: &str,
    test_releases: bool,
    rate_limit: &Mutex<Option<Instant>>,
    send: impl FnMut(&str, Duration) -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Option<Release>, CheckError> {
    check_pages(project, test_releases, pages(project, rate_limit, send))
}

fn pages<'a>(
    project: &'a str,
    rate_limit: &'a Mutex<Option<Instant>>,
    mut send: impl FnMut(&str, Duration) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> + 'a,
) -> impl FnMut(u32) -> Result<serde_json::Value, CheckError> + 'a {
    // Share the budget and a single retry across every page, even on a slow connection.
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let mut can_retry = true;
    move |page| {
        let url = format!("https://api.github.com/repos/{project}/releases?per_page={PER_PAGE}&page={page}");
        loop {
            let now = Instant::now();
            let resume = *rate_limit.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = resume.filter(|&at| at > now) {
                return Err(rate_message(at - now).into());
            }
            let timeout = deadline.checked_duration_since(now).ok_or_else(|| CheckError {
                message: TIMED_OUT.into(),
                transient: true,
            })?;
            let result = send(&url, timeout);
            let transient = match &result {
                Ok(response) => {
                    matches!(response.status().as_u16(), 500 | 502 | 503 | 504) && !response.headers().contains_key("retry-after")
                }
                Err(e) => matches!(e, ureq::Error::ConnectionFailed | ureq::Error::Timeout(_) | ureq::Error::Io(_)),
            };
            if can_retry && transient && deadline.saturating_duration_since(Instant::now()) > Duration::from_millis(250) {
                can_retry = false;
                drop(result);
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            let response = result.map_err(|e| match e {
                ureq::Error::Timeout(_) => transport_error(&e, TIMED_OUT),
                _ => transport_error(&e, "Could not reach GitHub. Check your connection and try again."),
            })?;
            match response.status().as_u16() {
                200 => {}
                403 | 429 => {
                    let wait = retry_after(response.headers(), SystemTime::now());
                    *rate_limit.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + wait);
                    return Err(rate_message(wait).into());
                }
                401 | 404 => return Err(format!("GitHub couldn't find a public project named {project}. Check App settings.").into()),
                300..=399 => return Err("The GitHub project may have moved. Check the project name in App settings.".into()),
                code => {
                    return Err(CheckError {
                        message: format!("GitHub returned HTTP {code}. Try again later."),
                        transient,
                    })
                }
            }
            return read_page(response.into_body());
        }
    }
}

/// Beta 2 introduced the desktop readiness handshake for automatic rollback on failed startup.
#[cfg(feature = "desktop")]
pub(crate) const FIRST_SWITCHABLE: &str = "0.1.0-beta.2";

#[cfg(feature = "desktop")]
pub(crate) struct VersionChoice {
    pub release: Release,
    pub date: Option<String>,
    pub latest: bool,
}

#[cfg(feature = "desktop")]
pub(crate) fn versions() -> Result<Vec<VersionChoice>, CheckError> {
    version_list(pages(crate::config::UPDATE_PROJECT, &RATE_LIMIT, send_page))
}

/// Separate from the automatic offer. Never follow a custom project's history for a rollback.
#[cfg(feature = "desktop")]
fn version_list(mut fetch: impl FnMut(u32) -> Result<serde_json::Value, CheckError>) -> Result<Vec<VersionChoice>, CheckError> {
    use crate::config::UPDATE_PROJECT;
    let mut choices = std::collections::BTreeMap::new();
    let minimum = version(FIRST_SWITCHABLE).unwrap();
    for page in 1..=MAX_PAGES {
        let list = fetch(page)?;
        let rows = list.as_array().ok_or(INVALID_LIST)?;
        for row in rows {
            let Some(key) = eligible_version(row, true).filter(|v| v >= &minimum) else {
                continue;
            };
            let tag = row["tag_name"].as_str().unwrap();
            let number = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
            let Some(files) = package(row, UPDATE_PROJECT, tag, number) else {
                continue;
            };
            let Some(release) = offer(row, UPDATE_PROJECT, Some(files)) else {
                continue;
            };
            let date = row["published_at"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.format("%b %-d, %Y").to_string());
            // Equal-precedence tags cannot be distinguished as upgrades or downgrades.
            choices
                .entry(key)
                .and_modify(|old: &mut Option<VersionChoice>| {
                    if old.as_ref().is_some_and(|v| v.release != release) {
                        *old = None;
                    }
                })
                .or_insert(Some(VersionChoice {
                    release,
                    date,
                    latest: false,
                }));
        }
        if rows.len() < PER_PAGE {
            break;
        }
    }
    if let Some(latest) = choices.values_mut().rev().flatten().next() {
        latest.latest = true;
    }
    // Unpublished builds and builds differing only by metadata are never install targets.
    let installed = env!("CARGO_PKG_VERSION");
    let slot = choices.entry(version(installed).unwrap()).or_default();
    if slot.as_ref().is_none_or(|v| v.release.version != installed) {
        *slot = Some(VersionChoice {
            release: Release {
                version: installed.into(),
                page: String::new(),
                notes: None,
                package: None,
            },
            date: None,
            latest: false,
        });
    }
    Ok(choices.into_values().rev().flatten().collect())
}

#[cfg(feature = "desktop")]
pub(crate) fn official_asset(asset: &Asset, number: &str) -> bool {
    ["v", "V", ""].into_iter().any(|prefix| {
        release_link(
            &asset.url,
            crate::config::UPDATE_PROJECT,
            &format!("download/{prefix}{number}/{}", asset.name),
        )
    })
}

fn read_page(mut body: ureq::Body) -> Result<serde_json::Value, CheckError> {
    let data = body.with_config().limit(MAX_ANSWER + 1).read_to_vec().map_err(|e| match e {
        ureq::Error::Timeout(_) => transport_error(&e, TIMED_OUT),
        ureq::Error::BodyExceedsLimit(_) => "GitHub's release list is too large to read safely.".into(),
        _ => transport_error(&e, "The connection to GitHub was interrupted. Try again."),
    })?;
    let value: serde_json::Value = serde_json::from_slice(&data).map_err(|_| INVALID_LIST)?;
    // A malformed feed must never turn a preview into a stable release or
    // make a failed check look like an up-to-date installation.
    let releases = value.as_array().ok_or(INVALID_LIST)?;
    let valid = |r: &serde_json::Value| {
        r["draft"].is_boolean()
            && r["prerelease"].is_boolean()
            && r["tag_name"].as_str().is_some_and(|tag| !tag.is_empty())
            && r["assets"].as_array().is_some_and(|assets| {
                assets
                    .iter()
                    .all(|asset| asset["name"].is_string() && asset["browser_download_url"].is_string())
            })
    };
    if releases.len() > PER_PAGE || !releases.iter().all(valid) {
        return Err(INVALID_LIST.into());
    }
    Ok(value)
}

/// Reads release pages until the list ends or the page cap is reached, then picks the newest eligible
/// release over all of them. Ending at the cap with no eligible release at all can't say the app is current.
fn check_pages(
    project: &str,
    test_releases: bool,
    mut fetch: impl FnMut(u32) -> Result<serde_json::Value, CheckError>,
) -> Result<Option<Release>, CheckError> {
    let mut found: Option<Release> = None;
    let mut eligible = false;
    for page in 1..=MAX_PAGES {
        // A later page failing doesn't hide what the earlier ones already showed.
        let list = match fetch(page) {
            Ok(list) if list.is_array() => list,
            Ok(_) => return found.map(Some).ok_or_else(|| INVALID_LIST.into()),
            Err(error) => return found.map(Some).ok_or(error),
        };
        eligible |= has_eligible(&list, test_releases);
        // Always compare against the installed version. A page-only offer on an
        // earlier page may have a higher version than the best Windows package.
        if let Some(candidate) = find(&list, env!("CARGO_PKG_VERSION"), test_releases, project) {
            if found.as_ref().is_none_or(|best| {
                if prefers_windows(project) && candidate.package.is_some() != best.package.is_some() {
                    candidate.package.is_some()
                } else {
                    newer(&candidate.version, &best.version)
                }
            }) {
                found = Some(candidate);
            }
        }
        if list.as_array().is_some_and(|values| values.len() < PER_PAGE) {
            return Ok(found);
        }
    }
    // Stopping at the page cap leaves releases unread, so with no update seen, "current" isn't established.
    if found.is_none() {
        return Err(if eligible {
            "GitHub's release list is too long to be sure there is no newer version"
        } else {
            "GitHub's release list is too long to find a published version in it"
        }
        .into());
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn github_retries_once_and_keeps_the_newest_offer_across_pages() {
        let mut requests = 0;
        let mut max = CHECK_TIMEOUT;
        let found = check_with("me/hub", false, &Mutex::new(None), |url, timeout| {
            requests += 1;
            assert!(timeout <= max);
            max = timeout;
            let page = if requests <= 2 { 1 } else { 2 };
            assert_eq!(
                url,
                format!("https://api.github.com/repos/me/hub/releases?per_page={PER_PAGE}&page={page}")
            );
            let response = ureq::http::Response::builder();
            if requests == 1 {
                return Ok(response
                    .status(502)
                    .body(ureq::Body::builder().data("gateway unavailable"))
                    .unwrap());
            }
            let mut release = release_json(if page == 1 { "98.0.0" } else { "99.0.0" }, "https://github.com");
            release["draft"] = json!(false);
            release["prerelease"] = json!(false);
            let data = json!(vec![release; if page == 1 { PER_PAGE } else { 1 }]).to_string();
            Ok(response.body(ureq::Body::builder().data(data)).unwrap())
        })
        .unwrap()
        .unwrap();
        assert_eq!(requests, 3);
        assert_eq!(found.version, "99.0.0");
        assert!(found.package.is_some());
    }

    #[test]
    fn github_rate_limit_blocks_followup_checks_until_the_reset() {
        let gate = Mutex::new(None);
        let result = check_with("me/hub", false, &gate, |_, _| {
            Ok(ureq::http::Response::builder()
                .status(429)
                .header("Retry-After", "120")
                .body(ureq::Body::builder().data(""))
                .unwrap())
        });
        let failure = result.unwrap_err();
        assert!(!failure.transient && failure.message.contains("2 minutes"));
        assert!(check_with("another/project", true, &gate, |_, _| panic!("retried too soon")).is_err());
        let mut headers = ureq::http::HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        headers.insert("x-ratelimit-reset", "400".parse().unwrap());
        assert_eq!(
            retry_after(&headers, SystemTime::UNIX_EPOCH + Duration::from_secs(100)),
            Duration::from_secs(300)
        );
        headers.insert("retry-after", "80".parse().unwrap());
        assert_eq!(retry_after(&headers, SystemTime::UNIX_EPOCH), Duration::from_secs(80));
    }

    #[test]
    fn github_errors_are_actionable_and_never_repeat_untrusted_text() {
        for (status, reason) in [(404, "public project"), (302, "moved"), (403, "limiting"), (422, "422")] {
            let error = check_with("me/hub", false, &Mutex::new(None), |_, _| {
                Ok(ureq::http::Response::builder()
                    .status(status)
                    .body(ureq::Body::builder().data("secret"))
                    .unwrap())
            })
            .unwrap_err();
            assert!(
                !error.transient && error.message.contains(reason) && !error.message.contains("secret"),
                "{error:?}"
            );
        }
        let error = check_with("me/hub", false, &Mutex::new(None), |_, _| Err(ureq::Error::HostNotFound)).unwrap_err();
        assert!(error.transient && error.message.contains("connection"));
    }

    #[test]
    fn only_temporary_github_failures_without_retry_after_allow_an_early_check() {
        for backoff in [false, true] {
            let mut attempts = 0;
            let failure = check_with("me/hub", false, &Mutex::new(None), |_, _| {
                attempts += 1;
                let mut response = ureq::http::Response::builder().status(503);
                if backoff {
                    response = response.header("Retry-After", "900");
                }
                Ok(response.body(ureq::Body::builder().data("")).unwrap())
            })
            .unwrap_err();
            assert_eq!(failure.transient, !backoff);
            assert_eq!(attempts, if backoff { 1 } else { 2 });
        }
    }

    #[test]
    fn github_checks_reject_broken_truncated_and_oversized_feeds() {
        for body in [
            "[",
            "[] extra",
            "{}",
            "[null]",
            r#"[{"tag_name":"v99.0.0","draft":false,"prerelease":"false","assets":[{}]}]"#,
            r#"[{"tag_name":"v99.0.0","draft":false,"prerelease":false,"assets":[null]}]"#,
        ] {
            assert_eq!(
                read_page(ureq::Body::builder().data(body)).unwrap_err(),
                CheckError::from(INVALID_LIST)
            );
        }
        let data = vec![b' '; MAX_ANSWER as usize + 2];
        let failure = read_page(ureq::Body::builder().data(data)).unwrap_err();
        assert!(!failure.transient && failure.message.contains("large"));
    }

    #[test]
    fn malformed_release_pages_are_not_evidence_of_being_current() {
        for bad in [json!({}), json!(null), json!("invalid")] {
            assert!(check_pages("me/hub", false, |_| Ok(bad.clone())).is_err());
            assert!(check_pages("me/hub", false, |page| Ok(if page == 1 {
                json!(vec![json!({}); PER_PAGE])
            } else {
                bad.clone()
            }))
            .is_err());
        }
    }
    #[test]
    fn a_project_is_read_from_a_name_or_a_link() {
        assert_eq!(project("me/hub").as_deref(), Some("me/hub"));
        assert_eq!(project(" https://github.com/me/ark-hub.git/ ").as_deref(), Some("me/ark-hub"));
        assert_eq!(project("github.com/me/hub").as_deref(), Some("me/hub"));
        assert_eq!(project("https://github.com/me/hub/releases/latest/").as_deref(), Some("me/hub"));
        for bad in ["../hub", "me/..", "me/.", "https://elsewhere/hub", "me/%2e%2e", "me/hub#bad"] {
            assert_eq!(project(bad), None, "{bad}");
        }
        assert_eq!(project(""), None);
        assert_eq!(project("me"), None);
        assert_eq!(project("https://gitlab.com/me/hub"), None);
        assert_eq!(project("me/hub?x=1"), None);
    }

    #[test]
    fn versions_compare_by_precedence() {
        let v = |s| version(s).unwrap();
        assert!(v("1.10.0") > v("1.9.9"));
        assert!(v("v1.2.0") > v("1.2.0-beta.2"));
        assert!(v("1.2.0-beta.10") > v("1.2.0-beta.2"));
        assert!(v("1.2.0-beta") > v("1.2.0-alpha.5"));
        assert!(v("1.2.0-alpha.1") > v("1.2.0-alpha"));
        // Numbers longer than a u64 still compare as numbers.
        assert!(v("1.0.0-99999999999999999999") < v("1.0.0-100000000000000000000"));
        assert!(v("1.0.0-100000000000000000000") < v("1.0.0-alpha"));
        assert_eq!(v("1.2.3+build"), v("1.2.3"));
        assert!(version("1.2").is_none() && version("01.2.3").is_none() && version("1.2.3-").is_none());
        assert!(version("vv1.2.3").is_none());
        // Strict versions reject leading zeroes in numeric prerelease identifiers and empty build metadata.
        assert!(version("1.2.3-beta.01").is_none() && version("1.2.3+").is_none() && version("1.2.3+a..b").is_none());
        assert!(version("1.2.3-0.beta-2+exp.sha.5114f85").is_some());
    }

    #[test]
    fn only_a_newer_release_with_a_download_is_offered() {
        let asset = json!([{ "browser_download_url": "https://github.com/me/hub/releases/download/x.zip" }]);
        let list = json!([
            { "tag_name": "v0.3.0-beta.1", "assets": asset, "html_url": "https://github.com/me/hub/releases/tag/v0.3.0-beta.1" },
            { "tag_name": "v0.2.0", "assets": asset, "html_url": "https://github.com/me/hub/releases/tag/v0.2.0" },
            { "tag_name": "v9.0.0", "draft": true, "assets": asset },
            { "tag_name": "nightly", "assets": asset },
        ]);
        let found = find(&list, "0.1.0", false, "me/hub").unwrap();
        assert_eq!(
            found,
            Release {
                version: "0.2.0".into(),
                page: "https://github.com/me/hub/releases/tag/v0.2.0".into(),
                notes: None,
                package: None,
            }
        );
        assert_eq!(
            find(&list, "0.1.0", true, "me/hub").unwrap().version,
            "0.3.0-beta.1",
            "test releases when asked for"
        );
        assert_eq!(find(&list, "0.2.0", false, "me/hub"), None, "already the newest");
        // A release still waiting for its download must leave older releases eligible.
        let bare = json!([{ "tag_name": "1.0.0", "assets": [] }, { "tag_name": "0.9.0", "assets": asset }]);
        assert_eq!(find(&bare, "0.1.0", false, "me/hub").unwrap().version, "0.9.0");
        assert_eq!(find(&bare, "0.9.0", false, "me/hub"), None, "the newest has no download");
        let odd = json!([{ "tag_name": "1.0.0", "assets": asset, "html_url": "https://evil.example/x" }]);
        assert_eq!(
            find(&odd, "0.1.0", false, "me/hub").unwrap().page,
            "https://github.com/me/hub/releases"
        );
    }

    #[test]
    fn the_check_reads_on_past_a_page_of_previews() {
        let asset = json!([{ "browser_download_url": "https://github.com/me/hub/releases/download/x.zip" }]);
        let previews: Vec<_> = (0..PER_PAGE)
            .map(|i| json!({ "tag_name": format!("v99.0.0-beta.{i}"), "assets": asset }))
            .collect();
        let pages = [json!(previews), json!([{ "tag_name": "v98.0.0", "assets": asset }])];
        let mut asked = 0;
        let found = check_pages("me/hub", false, |page| {
            asked += 1;
            Ok(pages[page as usize - 1].clone())
        });
        assert_eq!(found.unwrap().unwrap().version, "98.0.0");
        assert_eq!(asked, 2);
        // A failure on a later page leaves the earlier answer standing, unless nothing eligible was seen.
        let mut page_one: Vec<_> = (0..PER_PAGE)
            .map(|i| json!({ "tag_name": format!("v99.0.0-beta.{i}"), "assets": asset }))
            .collect();
        let early = check_pages("me/hub", false, |page| {
            if page == 1 {
                Ok(json!(page_one))
            } else {
                Err("timed out".into())
            }
        });
        assert_eq!(early, Err("timed out".into()));
        page_one[0] = json!({ "tag_name": "v98.0.0", "assets": asset });
        let late = check_pages("me/hub", false, |page| {
            if page == 1 {
                Ok(json!(page_one))
            } else {
                Err("timed out".into())
            }
        });
        assert_eq!(late.unwrap().unwrap().version, "98.0.0");

        // Only previews on every page allowed: that can't be called up to date.
        let full: Vec<_> = (0..PER_PAGE)
            .map(|i| json!({ "tag_name": format!("v99.0.0-beta.{i}"), "assets": asset }))
            .collect();
        assert!(check_pages("me/hub", false, |_| Ok(json!(full))).is_err());
        // A short page ends the search.
        asked = 0;
        assert_eq!(
            check_pages("me/hub", false, |_| {
                asked += 1;
                Ok(json!([]))
            }),
            Ok(None)
        );
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_failed_later_page_is_unknown_unless_an_update_was_already_seen() {
        let asset = json!([{ "browser_download_url": "https://github.com/me/hub/releases/download/x.zip" }]);
        let mut page_one: Vec<_> = (0..PER_PAGE)
            .map(|i| json!({ "tag_name": format!("v99.0.0-beta.{i}"), "assets": asset }))
            .collect();
        // An eligible release that is older than this app, with more pages unread.
        page_one[0] = json!({ "tag_name": "v0.0.1", "assets": asset });
        let unknown = check_pages("me/hub", false, |page| {
            if page == 1 {
                Ok(json!(page_one))
            } else {
                Err("timed out".into())
            }
        });
        assert_eq!(unknown, Err("timed out".into()), "not 'already the latest'");
        page_one[0] = json!({ "tag_name": "v98.0.0", "assets": asset });
        let newer = check_pages("me/hub", false, |page| {
            if page == 1 {
                Ok(json!(page_one))
            } else {
                Err("timed out".into())
            }
        });
        assert_eq!(newer.unwrap().unwrap().version, "98.0.0", "a newer release already found stands");
    }

    #[test]
    fn the_page_cap_with_only_older_releases_is_unknown() {
        let asset = json!([{ "browser_download_url": "https://github.com/me/hub/releases/download/x.zip" }]);
        // Every page full of eligible releases that are older than this app.
        let old: Vec<_> = (0..PER_PAGE).map(|_| json!({ "tag_name": "v0.0.1", "assets": asset })).collect();
        assert!(
            check_pages("me/hub", false, |_| Ok(json!(old))).is_err(),
            "not 'already the latest'"
        );
        // A list that ends inside the cap is a real answer.
        let ends = |page: u32| {
            if page == 1 {
                Ok(json!(old))
            } else {
                Ok(json!([{ "tag_name": "v0.0.1", "assets": asset }]))
            }
        };
        assert_eq!(check_pages("me/hub", false, ends), Ok(None));
    }

    #[test]
    fn a_release_keeps_its_title_and_notes() {
        let asset = json!([{ "browser_download_url": "https://github.com/me/hub/releases/download/x.zip" }]);
        let list = json!([{ "tag_name": "v0.2.0", "name": " Spring update ", "body": "Fixed:\r\n- one\r\n- two\r\n", "assets": asset }]);
        let release = find(&list, "0.1.0", false, "me/hub").unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(
            release.notes,
            Some(Notes {
                name: "Spring update".into(),
                body: "Fixed:\n- one\n- two".into()
            })
        );
        let bare = json!([{ "tag_name": "v0.3.0", "assets": asset }]);
        assert!(find(&bare, "0.1.0", false, "me/hub").unwrap().notes.is_none());
    }

    #[test]
    fn long_notes_are_cut_at_a_whole_character() {
        let long = "é".repeat(MAX_NOTES);
        let cut = cap_notes(&long);
        assert!(cut.len() < MAX_NOTES + 100, "{}", cut.len());
        assert!(cut.ends_with("The rest is on the release page."));
        assert_eq!(cap_notes("short"), "short");
    }

    #[test]
    fn stable_checks_honor_both_the_tag_and_publisher_flag() {
        let releases = json!([
            { "tag_name": "v2.0.0", "prerelease": true, "assets": [{}] },
            { "tag_name": "v1.9.0-beta.1", "prerelease": false, "assets": [{}] },
            { "tag_name": "v1.8.0", "prerelease": false, "assets": [{}] },
        ]);
        assert_eq!(find(&releases, "1.0.0", false, "me/hub").unwrap().version, "1.8.0");
        assert_eq!(find(&releases, "1.0.0", true, "me/hub").unwrap().version, "2.0.0");
        assert!(!has_eligible(&json!([releases[0], releases[1]]), false));
    }

    /// The legacy Windows client only opens the GitHub page, so the Linux assets PR 7 adds beside the Windows zip
    /// change nothing for it, and a Linux-only release is kept from it as a draft or by its `linux-v` tag.
    #[test]
    fn a_release_with_linux_assets_offers_windows_only_its_github_page() {
        let names = [
            "ark-server-hub-0.0.2.zip",
            "ark-server-hub-0.0.2-source.zip",
            "ark-server-hub-0.0.2-linux-x86_64-headless.tar.gz",
            "ark-server-hub-0.0.2-linux-x86_64-desktop.tar.gz",
            "ark-server-hub-0.0.2-linux-aarch64-headless.tar.gz",
            "ark-server-hub-0.0.2-linux-aarch64-desktop.tar.gz",
            "release-manifest.json",
            "SHA256SUMS.txt",
            "SHA256SUMS.txt.minisig",
        ];
        let assets = |version: &str, names: &[&str]| -> serde_json::Value {
            names
                .iter()
                .map(|name| {
                    let name = name.replace("0.0.2", version);
                    json!({ "name": name, "size": 10, "browser_download_url": format!("https://github.com/me/hub/releases/download/v{version}/{name}") })
                })
                .collect()
        };
        let linux_only: Vec<&str> = names.iter().copied().filter(|name| !name.ends_with(".zip")).collect();
        let list = json!([
            { "tag_name": "v0.0.3", "draft": true, "assets": assets("0.0.3", &linux_only) },
            { "tag_name": "linux-v0.0.3-preview.1", "prerelease": true, "assets": assets("0.0.3", &linux_only) },
            { "tag_name": "v0.0.2", "assets": assets("0.0.2", &names), "html_url": "https://github.com/me/hub/releases/tag/v0.0.2" },
        ]);
        for test_releases in [false, true] {
            // Exhaustive, so a download field added to Release fails here first.
            let Release {
                version,
                page,
                notes,
                package,
            } = find(&list, "0.0.1", test_releases, "me/hub").unwrap();
            assert_eq!(
                (version.as_str(), page.as_str(), notes),
                ("0.0.2", "https://github.com/me/hub/releases/tag/v0.0.2", None)
            );
            // The Linux archives beside it are never what Windows installs.
            let names = package.map(|p| [p.archive.name, p.sums.name, p.signature.name]);
            assert_eq!(
                names,
                Some([
                    "ark-server-hub-0.0.2.zip".into(),
                    "SHA256SUMS.txt".into(),
                    "SHA256SUMS.txt.minisig".into()
                ])
            );
        }
        // A Linux-only release published as a draft is never offered, even as the only newer one.
        let drafts = json!([list[0], list[1]]);
        assert_eq!(find(&drafts, "0.0.1", true, "me/hub"), None);
        assert!(!has_eligible(&drafts, true));
    }

    /// A releases answer as GitHub gives it, with the Windows package and what else a release carries.
    fn release_json(version: &str, host: &str) -> serde_json::Value {
        let asset = |name: &str| json!({ "name": name, "size": 100, "browser_download_url": format!("{host}/me/hub/releases/download/v{version}/{name}") });
        json!({
            "tag_name": format!("v{version}"),
            "html_url": format!("https://github.com/me/hub/releases/tag/v{version}"),
            "assets": [
                asset(&format!("ark-server-hub-{version}-source.zip")),
                asset(&format!("ark-server-hub-{version}.zip")),
                asset("SHA256SUMS-linux-x86_64.txt"),
                asset("SHA256SUMS.txt"),
                asset("SHA256SUMS.txt.minisig"),
                asset("release-manifest.json"),
            ],
        })
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn manual_history_only_offers_compatible_official_packages_in_version_order() {
        let official = |v| {
            let mut r: serde_json::Value = serde_json::from_str(
                &release_json(v, "https://github.com")
                    .to_string()
                    .replace("me/hub", crate::config::UPDATE_PROJECT),
            )
            .unwrap();
            r["published_at"] = json!("2026-12-09T18:00:00Z");
            r
        };
        let mut draft = official("99.0.0");
        draft["draft"] = json!(true);
        let mut unsigned = official("98.0.0");
        unsigned["assets"][4]["state"] = json!("pending");
        let foreign = release_json("97.0.0", "https://github.com");
        let list = version_list(|p| {
            Ok(if p == 1 {
                json!(vec![official(FIRST_SWITCHABLE); PER_PAGE])
            } else {
                json!([
                    draft,
                    unsigned,
                    foreign,
                    official("0.1.0-beta.1"),
                    official("9.0.0-beta.2"),
                    official("9.0.0-beta.10"),
                    official("10.0.0+a"),
                    official("10.0.0+b")
                ])
            })
        })
        .unwrap();
        assert_eq!(
            list.iter().map(|v| v.release.version.as_str()).collect::<Vec<_>>(),
            ["9.0.0-beta.10", "9.0.0-beta.2", env!("CARGO_PKG_VERSION"), FIRST_SWITCHABLE]
        );
        assert!(list[0].latest && list.iter().skip(1).all(|r| !r.latest));
        assert_eq!(list[0].date.as_deref(), Some("Dec 9, 2026"));
        assert!(list[2].release.package.is_none());
        assert!(version_list(|_| Ok(json!({"message":"bad"}))).is_err());
        assert!(version_list(|p| if p == 1 {
            Ok(json!(vec![official(FIRST_SWITCHABLE); PER_PAGE]))
        } else {
            Err("rate limited".into())
        })
        .is_err());
    }

    #[test]
    fn offers_obey_the_download_limits() {
        for (slot, limit) in [(1, MAX_ARCHIVE), (3, MAX_SUMS), (4, MAX_SIGNATURE)] {
            let mut release = release_json("1.0.0", "https://github.com");
            for size in [limit, limit + 1] {
                release["assets"][slot]["size"] = json!(size);
                let found = find(&json!([release]), "0.9.0", false, "me/hub").unwrap();
                assert_eq!(found.package.is_some(), size == limit);
            }
        }
    }

    #[test]
    #[cfg(windows)]
    fn incomplete_official_releases_do_not_hide_windows_updates_across_pages() {
        let project = crate::config::UPDATE_PROJECT;
        let official = |version| {
            let text = release_json(version, "https://github.com").to_string().replace("me/hub", project);
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        let mut partial = official("900.0.2-beta.1");
        partial["assets"][4]["state"] = json!("starter");
        let full = official("900.0.1-beta.1");
        let both = json!([partial, full]);
        assert!(find(&both, "900.0.0", false, project).is_none());
        assert!(find(&both, "900.0.1-beta.1", true, project).unwrap().package.is_none());
        assert_eq!(find(&both, "900.0.0", true, project).unwrap().version, "900.0.1-beta.1");
        for order in [[&partial, &full], [&full, &partial]] {
            let best = check_pages(project, true, |page| match page {
                1 => Ok(json!(vec![order[0]; PER_PAGE])),
                _ => Ok(json!([order[1]])),
            })
            .unwrap()
            .unwrap();
            assert!(best.package.is_some());
            assert_eq!(best.version, "900.0.1-beta.1");
        }
    }

    #[test]
    fn the_page_and_downloads_must_match_the_selected_repository_and_tag() {
        let mut release = release_json("0.3.0", "https://github.com");
        release["html_url"] = json!("https://github.com/someone/else/releases/tag/v0.3.0");
        let found = find(&json!([release]), "0.2.0", false, "Me/Hub").unwrap();
        assert_eq!(found.page, "https://github.com/Me/Hub/releases");
        assert!(found.package.is_some(), "repository names ignore case");
        for path in [
            "me/else/releases/download/v0.3.0/SHA256SUMS.txt",
            "me/hub/releases/download/v0.4.0/SHA256SUMS.txt",
            "me/hub/releases/download/v0.3.0/SHA256SUMS.txt?other",
            "me/hub/releases/download/v0.3.0/other",
        ] {
            release["assets"][3]["browser_download_url"] = json!(format!("https://github.com/{path}"));
            assert!(
                find(&json!([release]), "0.2.0", false, "me/hub").unwrap().package.is_none(),
                "{path}"
            );
        }
        let mut release = release_json("0.3.0+build", "https://github.com");
        release["assets"][3]["browser_download_url"] = json!("https://github.com/me/hub/releases/download/v0.3.0%2Bbuild/SHA256SUMS.txt");
        assert!(find(&json!([release]), "0.2.0", false, "me/hub").unwrap().package.is_some());
        release["assets"][1]["state"] = json!("starter");
        assert!(find(&json!([release]), "0.2.0", false, "me/hub").unwrap().package.is_none());
        release["assets"][1]["state"] = json!("uploaded");
        release["assets"][1]["size"] = json!(0);
        assert!(find(&json!([release]), "0.2.0", false, "me/hub").unwrap().package.is_none());
    }

    #[test]
    fn reg_f4_the_windows_package_is_picked_from_a_releases_answer() {
        let list = json!([release_json("0.3.0", "https://github.com")]);
        let package = find(&list, "0.2.0", false, "me/hub").unwrap().package.unwrap();
        let base = "https://github.com/me/hub/releases/download/v0.3.0";
        assert_eq!(
            package.archive,
            Asset {
                name: "ark-server-hub-0.3.0.zip".into(),
                url: format!("{base}/ark-server-hub-0.3.0.zip"),
                size: 100
            }
        );
        assert_eq!(package.sums.url, format!("{base}/SHA256SUMS.txt"));
        assert_eq!(package.signature.url, format!("{base}/SHA256SUMS.txt.minisig"));
    }

    #[test]
    fn reg_f4_a_package_off_github_or_incomplete_is_not_offered_for_install() {
        // Offered still, for its page, but nothing is downloaded from anywhere but github.com.
        for host in ["https://evil.example", "http://github.com", "https://github.com.evil.example"] {
            let list = json!([release_json("0.3.0", host)]);
            let release = find(&list, "0.2.0", false, "me/hub").unwrap();
            assert_eq!((release.version.as_str(), release.package), ("0.3.0", None), "{host}");
        }
        let mut odd = release_json("0.3.0", "https://github.com");
        // Missing its signature, a size, or with the archive listed twice: no install.
        let mut unsigned = odd.clone();
        unsigned["assets"]
            .as_array_mut()
            .unwrap()
            .retain(|a| a["name"] != "SHA256SUMS.txt.minisig");
        let mut sizeless = odd.clone();
        sizeless["assets"][1]["size"] = json!(null);
        let archive = odd["assets"][1].clone();
        odd["assets"].as_array_mut().unwrap().push(archive);
        for release in [unsigned, sizeless, odd] {
            assert_eq!(find(&json!([release]), "0.2.0", false, "me/hub").unwrap().package, None);
        }
    }

    #[test]
    fn reg_f4_only_a_strictly_newer_version_counts_as_newer() {
        assert!(newer("0.3.0", "0.2.9"));
        assert!(newer("1.0.0", "1.0.0-beta.2"));
        assert!(!newer("0.2.0", "0.2.0"));
        assert!(!newer("0.1.9", "0.2.0"));
        assert!(!newer("garbage", "0.2.0") && !newer("0.3.0", "garbage"));
    }

    #[test]
    fn this_build_has_a_version_the_check_understands() {
        assert!(version(env!("CARGO_PKG_VERSION")).is_some());
    }
}
