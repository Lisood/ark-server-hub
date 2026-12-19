//! ASA mod browsing, optional personal keys and public fallback lookups by ID.
use crate::config::Server;
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod import;
mod list_file;
pub(crate) use import::{copy_installed, import_list, import_marked_list, import_root, ModImportPreview, ModImportSource, ModMarks};
#[cfg(all(test, feature = "desktop"))]
pub(crate) use list_file::parse_mod_list;
pub(crate) use list_file::read_mod_list_file;
#[cfg(feature = "desktop")]
pub(crate) use list_file::MARKS;

const GAME_ID: u32 = 83_374;
const API: &str = "https://api.curseforge.com/v1";
const ASA_API: &str = "https://83374.api.curseforge.com/v1";
#[cfg(asa_client)]
const ASA_CLIENT: &str = include_str!("../.cargo/asa-client.key");
#[cfg(not(asa_client))]
const ASA_CLIENT: &str = "";
const SERVER_PLATFORM: &str = "windows_server";
const MAX_PICTURE: u64 = 4 * 1024 * 1024;
/// The most pixels along a side, and bytes to decode into, for a downloaded picture.
const MAX_PICTURE_SIDE: u32 = 4096;
const MAX_PICTURE_MEMORY: u64 = 96 * 1024 * 1024;
/// CurseForge refuses to page past this many results.
const MAX_RESULTS: u32 = 10_000;
/// Keep four lines of text beside each picture and allow up to 150% display scaling.
pub(crate) const CARD_IMAGE_POINTS: u32 = 96;
const THUMBNAIL: u32 = CARD_IMAGE_POINTS * 3 / 2;
const MODS_PER_REQUEST: usize = 50;
const REQUEST_LIMIT: Duration = Duration::from_secs(20);
/// A free service that answers for one mod at a time with no key, and asks for only a few requests a second.
const PUBLIC_API: &str = "https://api.cfwidget.com";
const PUBLIC_PAUSE: Duration = Duration::from_millis(250);
/// A mod new to that service is queued, which takes a few seconds.
const PUBLIC_QUEUE_WAIT: Duration = Duration::from_secs(3);
/// Joins a mod's facts in one string; the interface splits on it and shows plain space instead.
pub const FACT_SEPARATOR: &str = "  |  ";
/// Space between the facts of a search result, so they read as separate pieces without bars.
pub const FACT_GAP: &str = "     ";
pub const SORTS: [(u32, &str); 5] = [
    (1, "Relevancy"),
    (2, "Popularity"),
    (3, "Last updated"),
    (4, "A-Z"),
    (6, "Total downloads"),
];

/// `default` covers a missing key but not an explicit `null`, which would fail the whole page of results.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// A `null` availability counts as listed, like a missing one.
fn listed_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(true))
}

#[derive(Clone, Debug, Deserialize)]
pub struct ModFile {
    #[serde(default, deserialize_with = "or_default")]
    pub id: u64,
    #[serde(default, deserialize_with = "or_default", rename = "fileName", alias = "name")]
    pub name: String,
    #[serde(default, deserialize_with = "or_default", rename = "fileLength", alias = "filesize")]
    pub size: u64,
    #[serde(default, deserialize_with = "or_default", rename = "fileDate", alias = "uploaded_at")]
    pub date: String,
    #[serde(default, deserialize_with = "or_default", rename = "gameVersions", alias = "versions")]
    pub versions: Vec<String>,
    /// CurseForge leaves this out for mods whose author blocks outside downloads.
    #[serde(default, rename = "downloadUrl")]
    pub download_url: Option<String>,
    /// CurseForge's FileReleaseType: 1 release, 2 beta, 3 alpha. The public lookup leaves it out (0).
    #[serde(default, deserialize_with = "or_default", rename = "releaseType")]
    pub release_type: u8,
    /// The checksums CurseForge publishes for the file, which a download is checked against.
    #[serde(default, deserialize_with = "or_default")]
    pub hashes: Vec<FileHash>,
}

/// One checksum of a CurseForge file; `algo` 1 is SHA-1 and 2 is MD5.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct FileHash {
    #[serde(default, deserialize_with = "or_default")]
    pub value: String,
    #[serde(default, deserialize_with = "or_default")]
    pub algo: u8,
}

impl ModFile {
    /// The checksum of kind `algo` (1 SHA-1, 2 MD5) CurseForge lists for the file, lowercase, when it lists one.
    fn hash(&self, algo: u8) -> Option<String> {
        self.hashes
            .iter()
            .find(|h| h.algo == algo && !h.value.trim().is_empty())
            .map(|h| h.value.trim().to_ascii_lowercase())
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ModInfo {
    pub id: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub name: String,
    #[serde(default, deserialize_with = "or_default")]
    pub summary: String,
    #[serde(default, deserialize_with = "or_default", rename = "downloadCount")]
    pub downloads: f64,
    #[serde(default, deserialize_with = "or_default", rename = "latestFiles")]
    pub files: Vec<ModFile>,
    #[serde(default, deserialize_with = "or_default")]
    pub categories: Vec<Category>,
    #[serde(default, deserialize_with = "or_default")]
    pub links: ModLinks,
    #[serde(default)]
    pub logo: Option<ModLogo>,
    #[serde(default, deserialize_with = "or_default", rename = "dateCreated")]
    pub created: String,
    #[serde(default, deserialize_with = "or_default", rename = "mainFileId")]
    pub main_file: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub authors: Vec<Author>,
    #[serde(default = "listed", deserialize_with = "listed_or_null", rename = "isAvailable")]
    pub available: bool,
    /// The line of facts shown under a search result, worked out once rather than on every frame.
    #[serde(skip)]
    pub details: String,
    /// The author, downloads and size line of a result card, also worked out once.
    #[serde(skip)]
    pub line: String,
}

fn listed() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
pub struct Author {
    #[serde(default, deserialize_with = "or_default", alias = "username")]
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ModLinks {
    #[serde(default, rename = "websiteUrl")]
    pub website: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ModLogo {
    #[serde(default, deserialize_with = "or_default", rename = "thumbnailUrl")]
    pub thumbnail: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Category {
    pub id: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub name: String,
}

/// One mod as the public service describes it.
#[derive(Deserialize)]
struct PublicMod {
    id: u64,
    #[serde(default, deserialize_with = "or_default")]
    title: String,
    #[serde(default, deserialize_with = "or_default")]
    summary: String,
    #[serde(default, deserialize_with = "or_default")]
    downloads: PublicDownloads,
    #[serde(default, deserialize_with = "or_default")]
    files: Vec<ModFile>,
    #[serde(default)]
    download: Option<ModFile>,
    #[serde(default, deserialize_with = "or_default")]
    members: Vec<Author>,
    #[serde(default, deserialize_with = "or_default")]
    urls: PublicUrls,
    /// The mod's small picture, 256 by 256 on CurseForge's own image server.
    #[serde(default)]
    thumbnail: Option<String>,
}

#[derive(Default, Deserialize)]
struct PublicDownloads {
    #[serde(default, deserialize_with = "or_default")]
    total: f64,
}

#[derive(Default, Deserialize)]
struct PublicUrls {
    curseforge: Option<String>,
}

impl From<PublicMod> for ModInfo {
    fn from(found: PublicMod) -> Self {
        ModInfo {
            id: found.id,
            name: found.title,
            summary: found.summary,
            downloads: found.downloads.total,
            files: found.files,
            categories: Vec::new(),
            links: ModLinks {
                website: found.urls.curseforge,
            },
            logo: found.thumbnail.map(|thumbnail| ModLogo { thumbnail }),
            created: String::new(),
            main_file: found.download.map_or(0, |file| file.id),
            authors: found.members,
            available: true,
            details: String::new(),
            line: String::new(),
        }
    }
}

#[allow(clippy::large_enum_variant, reason = "one short-lived reply per lookup; boxing buys nothing")]
enum PublicReply {
    Found(ModInfo),
    Missing,
    Queued,
}

#[derive(Deserialize)]
struct Reply<T> {
    // A default by path, as a plain `default` makes serde ask for `T: Default`.
    #[serde(default = "Vec::new", deserialize_with = "or_default", bound(deserialize = "T: Deserialize<'de>"))]
    data: Vec<T>,
    #[serde(default, deserialize_with = "or_default")]
    pagination: Pagination,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub struct Pagination {
    #[serde(default, deserialize_with = "or_default")]
    pub index: u32,
    #[serde(default, deserialize_with = "or_default", rename = "resultCount")]
    pub shown: u32,
    #[serde(default, deserialize_with = "or_default", rename = "totalCount")]
    pub total: u32,
}

impl Pagination {
    /// The position of the last result on this page, counting from 1.
    pub fn last(self) -> u32 {
        self.index.saturating_add(self.shown)
    }

    pub fn has_more(self) -> bool {
        self.last() < self.total.min(MAX_RESULTS)
    }
}

/// The file a server has, from the game's own library.
#[derive(Clone, Debug, Default, PartialEq)]
struct Downloaded {
    file: u64,
    date: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Freshness {
    UpToDate,
    UpdateReady,
    NotDownloaded,
    Unknown,
    Gone,
}

/// What CurseForge and the server's own records say about one mod, worked out once for showing.
#[derive(Clone, Debug)]
pub struct ModCheck {
    pub freshness: Freshness,
    /// An installed file ID has a newer full Windows server release, not just a beta or alpha.
    pub restart_eligible: bool,
    pub name: Option<String>,
    pub facts: String,
    pub summary: String,
    pub website: Option<String>,
    /// CurseForge's small picture of the mod, so the installed list can show it.
    pub picture: Option<String>,
}

#[derive(Debug)]
pub struct SearchPage {
    pub mods: Vec<ModInfo>,
    pub pagination: Pagination,
}

#[derive(Clone, Default)]
pub struct Query {
    pub term: String,
    pub sort: u32,
    pub categories: Vec<u64>,
    pub excluded: Vec<u64>,
    pub page: u32,
    pub per_page: u32,
}

fn connection(key: &str) -> Result<(&str, &str), String> {
    select_connection(key, ASA_CLIENT)
}

pub(crate) fn has_connection(key: &str) -> bool {
    !key.trim().is_empty() || !ASA_CLIENT.trim().is_empty()
}

fn select_connection<'a>(key: &'a str, client: &'a str) -> Result<(&'static str, &'a str), String> {
    let key = key.trim();
    if !key.is_empty() {
        Ok((API, key))
    } else if !client.trim().is_empty() {
        Ok((ASA_API, client.trim()))
    } else {
        Err("This build needs a CurseForge API key under App settings → Mod search.".into())
    }
}

fn api_error(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(401 | 403) => "CurseForge rejected the connection. Check the key under App settings → Mod search.".into(),
        ureq::Error::StatusCode(429) => "CurseForge is busy. Wait a little, then try again.".into(),
        other => format!("CurseForge didn't answer: {other}"),
    }
}

/// Normalizes page size before calculating its offset and stays inside CurseForge's result limit.
fn page_bounds(query: &Query) -> (u32, u32) {
    let size = query.per_page.clamp(1, 50);
    let last_page = (MAX_RESULTS - 1) / size;
    let index = query.page.min(last_page) * size;
    (size.min(MAX_RESULTS - index), index)
}

fn get<T: serde::de::DeserializeOwned>(key: &str, path: &str, params: &[(&str, String)]) -> Result<Vec<T>, String> {
    get_reply(key, path, params).map(|reply| reply.data)
}

/// `request` with the connection key, the headers of a server's own request and the usual time limit. It never
/// follows a redirect: the key must not travel to whatever server a redirect names.
fn keyed<B>(request: ureq::RequestBuilder<B>, key: &str) -> ureq::RequestBuilder<B> {
    request
        .config()
        .timeout_global(Some(REQUEST_LIMIT))
        .max_redirects(0)
        .build()
        .header("x-api-key", key)
        .header("x-platform", SERVER_PLATFORM)
        .header("x-mod-server-request", "true")
}

fn get_reply<T: serde::de::DeserializeOwned>(key: &str, path: &str, params: &[(&str, String)]) -> Result<Reply<T>, String> {
    let (api, key) = connection(key)?;
    let mut request = keyed(crate::net::http().get(format!("{api}{path}")), key).query("gameId", GAME_ID.to_string());
    for (name, value) in params {
        request = request.query(*name, value);
    }
    request.call().map_err(api_error)?.body_mut().read_json().map_err(|e| e.to_string())
}

pub fn search(key: &str, query: &Query) -> Result<SearchPage, String> {
    let (page_size, index) = page_bounds(query);
    let mut params = vec![
        ("searchFilter", query.term.trim().to_string()),
        ("sortField", query.sort.max(1).to_string()),
        ("sortOrder", if query.sort == 4 { "asc" } else { "desc" }.to_string()),
        ("pageSize", page_size.to_string()),
        ("index", index.to_string()),
    ];
    match query.categories.as_slice() {
        [] => {}
        [only] => params.push(("categoryId", only.to_string())),
        many => {
            let ids: Vec<String> = many.iter().map(u64::to_string).collect();
            params.push(("categoryIds", format!("[{}]", ids.join(","))));
        }
    }
    let reply: Reply<ModInfo> = get_reply(key, "/mods/search", &params)?;
    let mut mods = without_excluded(reply.data, &query.excluded);
    mods.iter_mut().for_each(fill);
    Ok(SearchPage {
        mods,
        pagination: reply.pagination,
    })
}

/// Every mod asked for that CurseForge knows, however long the list.
fn by_id(key: &str, ids: &[u64]) -> Result<Vec<ModInfo>, String> {
    #[derive(Deserialize)]
    struct IdReply {
        // A missing or null data field is a bad reply, not confirmation that every mod is gone.
        data: Vec<ModInfo>,
    }
    let (api, key) = connection(key)?;
    let mut found = Vec::new();
    let mut unique = ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    for ids in unique.chunks(MODS_PER_REQUEST) {
        let request = keyed(crate::net::http().post(format!("{api}/mods")), key);
        let mut reply: IdReply = request
            .send_json(serde_json::json!({ "modIds": ids }))
            .map_err(api_error)?
            .body_mut()
            .read_json()
            .map_err(|e| e.to_string())?;
        found.append(&mut reply.data);
    }
    Ok(found)
}

fn public_mod(id: u64) -> Result<PublicReply, String> {
    let request = crate::net::http()
        .get(format!("{PUBLIC_API}/{id}"))
        .config()
        .timeout_global(Some(REQUEST_LIMIT))
        .build();
    let mut reply = match request.call() {
        Ok(reply) => reply,
        Err(ureq::Error::StatusCode(404)) => return Ok(PublicReply::Missing),
        Err(error) => return Err(error.to_string()),
    };
    if reply.status() == 202 {
        return Ok(PublicReply::Queued);
    }
    let found: PublicMod = reply.body_mut().read_json().map_err(|e| e.to_string())?;
    if found.id != id {
        return Err("The public lookup answered with the wrong mod ID.".into());
    }
    Ok(PublicReply::Found(found.into()))
}

/// Every mod the public service knows, and apart from those the ones still queued after a second
/// try, which aren't missing.
fn public_by_id(
    ids: &[u64],
    fetch: impl Fn(u64) -> Result<PublicReply, String>,
    wait: impl Fn(Duration),
) -> Result<(Vec<ModInfo>, Vec<u64>), String> {
    let mut found = Vec::new();
    let mut asking = ids.to_vec();
    for attempt in 0..2 {
        if attempt > 0 && !asking.is_empty() {
            wait(PUBLIC_QUEUE_WAIT);
        }
        let mut queued = Vec::new();
        for id in asking {
            match fetch(id)? {
                PublicReply::Found(known) => found.push(known),
                PublicReply::Missing => {}
                PublicReply::Queued => queued.push(id),
            }
            wait(PUBLIC_PAUSE);
        }
        asking = queued;
    }
    Ok((found, asking))
}

/// Reads which file of each mod the server downloaded. The game writes IDs as `iD`.
fn downloaded_files(text: &str) -> HashMap<u64, Downloaded> {
    let library = match serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
        Ok(library) => library,
        Err(error) => {
            if !text.trim().is_empty() {
                crate::engine::write_app_log(
                    "app",
                    &format!("The game's mod library (library.json) couldn't be read, so installed mods may look missing: {error}"),
                );
            }
            return HashMap::new();
        }
    };
    let read = |entry: &serde_json::Value| {
        let file = &entry["installedFile"];
        let date = file["fileDate"].as_str().unwrap_or_default().to_string();
        Some((
            entry["details"]["iD"].as_u64()?,
            Downloaded {
                file: file["iD"].as_u64().or(file["id"].as_u64()).unwrap_or(0),
                date,
            },
        ))
    };
    library["installedMods"]
        .as_array()
        .map(|mods| mods.iter().filter_map(read).collect())
        .unwrap_or_default()
}

fn latest_file(found: &ModInfo) -> Option<&ModFile> {
    found.files.iter().find(|file| file.id == found.main_file).or(found.files.first())
}

/// Each release has a file per platform, with IDs moments apart, and a server only takes the
/// Windows server one, so the others say nothing about it.
fn server_file(found: &ModInfo) -> Option<&ModFile> {
    found.files.iter().filter(|file| for_servers(file)).max_by_key(|file| file.id)
}

/// CurseForge's File has no platform field, so the name says it: `windowsserver`, or `windows` then
/// `server`, as words of their own between separators. `WindowsServerTools` and `NotWindowsServer` are not.
fn for_servers(file: &ModFile) -> bool {
    let name = file.name.to_ascii_lowercase();
    let words: Vec<&str> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words.contains(&"windowsserver") || words.windows(2).any(|pair| pair == ["windows", "server"])
}

/// The newest Windows server file that is a full release, as a beta or alpha file isn't what a
/// restart would be sure to load.
fn released_server_file(found: &ModInfo) -> Option<&ModFile> {
    found
        .files
        .iter()
        .filter(|file| file.release_type == 1 && for_servers(file))
        .max_by_key(|file| file.id)
}

fn newer_release(found: &ModInfo, installed: u64) -> Option<&ModFile> {
    if !found.available || installed == 0 {
        return None;
    }
    released_server_file(found).filter(|file| file.id > installed)
}

/// A file date in CurseForge's format (RFC 3339) or the game library's (`2026.11.04-23.19.52`, UTC),
/// as whole seconds since 1970: the library keeps no fractions, so none may count.
fn date_of(text: &str) -> Option<i64> {
    let text = text.trim();
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|date| date.timestamp())
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y.%m.%d-%H.%M.%S").map(|date| date.and_utc().timestamp()))
        .ok()
}

/// File IDs only ever go up, so a mod rolled back to an older file doesn't count as an update.
fn freshness(downloaded: Option<&Downloaded>, on_disk: bool, found: Option<&ModInfo>) -> Freshness {
    let Some(found) = found.filter(|found| found.available) else {
        return Freshness::Gone;
    };
    let Some(have) = downloaded else {
        // Files with no record can mean the game was writing its library when this looked.
        return if on_disk { Freshness::Unknown } else { Freshness::NotDownloaded };
    };
    let file = server_file(found);
    let latest = file.map_or(0, |file| file.id);
    let newer = if have.file > 0 && latest > 0 {
        Some(have.file < latest)
    } else {
        date_of(&have.date)
            .zip(file.and_then(|file| date_of(&file.date)))
            .map(|(have, latest)| have < latest)
    };
    match newer {
        Some(true) => Freshness::UpdateReady,
        Some(false) => Freshness::UpToDate,
        None => Freshness::Unknown,
    }
}

fn mod_check(downloaded: Option<&Downloaded>, on_disk: bool, found: Option<&ModInfo>) -> ModCheck {
    let freshness = freshness(downloaded, on_disk, found);
    let Some(found) = found else {
        return ModCheck {
            freshness,
            restart_eligible: false,
            name: None,
            facts: String::new(),
            summary: String::new(),
            website: None,
            picture: None,
        };
    };
    let author = found.authors.first().map(|author| format!("By {}", author.name));
    let updated = server_file(found).map(|file| format!("Updated {}", short_date(&file.date)));
    let downloads = Some(format!("{} downloads", short_count(found.downloads)));
    let size = server_file(found)
        .filter(|file| file.size > 0)
        .map(|file| format!("File size {}", size_text(file.size)));
    let copy = downloaded
        .filter(|have| !have.date.is_empty())
        .map(|have| format!("Your copy: {}", short_date(&have.date)));
    ModCheck {
        freshness,
        restart_eligible: downloaded.and_then(|have| newer_release(found, have.file)).is_some(),
        name: Some(found.name.trim().to_string()).filter(|name| !name.is_empty()),
        facts: [author, updated, downloads, size, copy]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(FACT_SEPARATOR),
        summary: found.summary.clone(),
        website: found.links.website.clone().filter(|url| curseforge_page(url)),
        picture: found
            .logo
            .as_ref()
            .map(|logo| logo.thumbnail.clone())
            .filter(|url| url.starts_with("https://")),
    }
}

pub(crate) fn library_path(server: &Server) -> PathBuf {
    server.mods_data_dir().join(GAME_ID.to_string()).join("library.json")
}

/// The Windows game records paths relative to Mods, even when the Hub reads them on Linux.
fn library_payload_folder(path: &str) -> Option<&str> {
    let (game, rest) = path.split_once(['/', '\\'])?;
    let mut parts = rest.split(['/', '\\']).filter(|part| !part.is_empty() && *part != ".");
    let folder = parts.next()?;
    (game == "83374"
        && parts.next().is_none()
        && !folder.ends_with(['.', ' '])
        && !folder.contains([':', '*', '?', '"', '<', '>', '|'])
        && !folder.chars().any(char::is_control)
        && mod_id_of(std::path::Path::new(folder)).is_some())
    .then_some(folder)
}

/// The library without records of folders that have gone, or None if nothing needs to change.
fn library_without_missing(text: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
    let mut library: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let mods = library["installedMods"].as_array_mut()?;
    let before = mods.len();
    mods.retain(|entry| entry["pathOnDisk"].as_str().and_then(library_payload_folder).is_none_or(&exists));
    (mods.len() != before).then(|| library.to_string())
}

/// A record of a deleted mod says it's still installed, so the two are kept in step. This also
/// clears what an unfinished download left behind. `partly` are folders only partly deleted, whose
/// records go too, so the game fetches those mods whole rather than load what's left of them.
fn tidy_library(server: &Server, partly: &[(PathBuf, std::io::Error)]) {
    let mods_dir = server.mods_dir();
    // Which records have gone is told from the mods folder, so one that isn't this server's own
    // can't say, and a library that isn't would be another install's records.
    // With no mods folder at all, every record is of a folder that's gone.
    let mods_problem = fs::symlink_metadata(&mods_dir)
        .is_ok()
        .then(|| mods_folder_problem(server))
        .flatten();
    if let Some(problem) = mods_problem.or_else(|| library_problem(server)) {
        crate::engine::write_app_log("app", &format!("The game's mod library wasn't tidied, as {problem}"));
        return;
    }
    let _ = fs::remove_dir_all(mods_dir.join(".temp"));
    let path = library_path(server);
    let Ok(text) = crate::ini::read_text(&path) else { return };
    if let Some(tidied) = library_without_missing(&text, |folder| {
        if partly
            .iter()
            .any(|(gone, _)| gone.file_name() == Some(std::ffi::OsStr::new(folder)))
        {
            return false;
        }
        // Don't follow links or prune records when a directory can't be read.
        match fs::symlink_metadata(mods_dir.join(folder)) {
            Ok(meta) => meta.is_dir() || meta.file_type().is_symlink(),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    }) {
        if let Err(error) = crate::config::atomic_write(&path, tidied.as_bytes()) {
            crate::engine::write_app_log("app", &format!("The game's mod library couldn't be tidied: {error}"));
        }
    }
}

/// Only manual lookups may use the public fallback. Never mask a rejected personal key.
fn manual_lookup(key: &str, ids: &[u64], fetch: impl Fn(u64) -> Result<PublicReply, String>) -> Result<(Vec<ModInfo>, Vec<u64>), String> {
    match by_id(key, ids) {
        Ok(found) => Ok((found, Vec::new())),
        Err(api_error) if key.trim().is_empty() => {
            public_by_id(ids, fetch, std::thread::sleep).map_err(|error| format!("{api_error} The backup lookup also failed ({error})."))
        }
        Err(error) => Err(error),
    }
}

/// Compares the game's installed Windows server files with the same platform on CurseForge.
pub fn check(key: &str, server: &Server, stopped: impl Fn() -> bool) -> Result<HashMap<u64, ModCheck>, String> {
    let fetch = |id| {
        if stopped() {
            Err("The check was no longer needed.".to_string())
        } else {
            public_mod(id)
        }
    };
    let (found, queued) = manual_lookup(key, &server.mods, fetch)?;
    let library = crate::ini::read_text(&library_path(server)).unwrap_or_else(|error| {
        crate::engine::write_app_log(
            &server.name,
            &format!("The game's mod library (library.json) couldn't be opened: {error}"),
        );
        String::new()
    });
    let downloaded = downloaded_files(&library);
    let folders = match folder_ids(&server.mods_dir()) {
        Ok(ids) => Some(ids),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    // A record with no folder is a mod whose files were deleted, which the server fetches again.
    let checked = |id: &u64| {
        let on_disk = folders.as_ref().is_some_and(|ids| ids.contains(id));
        let mut result = mod_check(
            downloaded.get(id).filter(|_| on_disk),
            on_disk,
            found.iter().find(|found| found.id == *id),
        );
        if folders.is_none() || queued.contains(id) {
            result.freshness = Freshness::Unknown;
        }
        (*id, result)
    };
    Ok(server.mods.iter().map(checked).collect())
}

/// A mod with a newer Windows server file on CurseForge than the one the server's library records,
/// or (`gone`) one CurseForge no longer offers.
#[derive(Clone, Debug, PartialEq)]
pub struct ModUpdate {
    pub id: u64,
    pub name: String,
    pub have: u64,
    pub latest: u64,
    /// When CurseForge's newer file was made.
    pub date: String,
    pub gone: bool,
}

/// Only a known installed file id below CurseForge's server file id is an update. Dates are never
/// compared here: only `freshness` reads the library's `fileDate` (`2026.11.04-23.19.52`), for display.
fn mod_update(id: u64, have: Option<&Downloaded>, found: Option<&ModInfo>) -> Option<ModUpdate> {
    let have = have.map_or(0, |have| have.file);
    let name = found
        .map(|info| info.name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.to_string());
    let Some(found) = found.filter(|found| found.available) else {
        return Some(ModUpdate {
            id,
            name,
            have,
            latest: 0,
            date: String::new(),
            gone: true,
        });
    };
    let file = newer_release(found, have)?;
    Some(ModUpdate {
        id,
        name,
        have,
        latest: file.id,
        date: file.date.clone(),
        gone: false,
    })
}

/// How long one CurseForge answer serves every server that asks, so servers with the same mods cost one request.
const SHARED_ANSWER: Duration = Duration::from_secs(120);

/// CurseForge's answer per mod id (None when it has no such mod) and the last failure, each with when it came.
#[derive(Default)]
struct Answers {
    found: Vec<(u64, Instant, Option<ModInfo>)>,
    failed: Option<(Instant, String)>,
}

#[derive(Default)]
struct ConnectionCache {
    fingerprint: Option<ring::digest::Digest>,
    answers: Answers,
}

impl ConnectionCache {
    fn for_key(&mut self, key: &str) -> &mut Answers {
        let fingerprint = ring::digest::digest(&ring::digest::SHA256, key.trim().as_bytes());
        if self.fingerprint.as_ref().map(AsRef::as_ref) != Some(fingerprint.as_ref()) {
            self.fingerprint = Some(fingerprint);
            self.answers = Answers::default();
        }
        &mut self.answers
    }
}

static ANSWERS: std::sync::LazyLock<Mutex<ConnectionCache>> = std::sync::LazyLock::new(Mutex::default);

/// Asks CurseForge only about mods without a recent answer. A recent failure (CurseForge being
/// busy above all) is given back without asking, so every server waits for the next round.
fn shared_by_id(
    answers: &mut Answers,
    ids: &[u64],
    now: Instant,
    fetch: impl FnOnce(&[u64]) -> Result<Vec<ModInfo>, String>,
) -> Result<Vec<ModInfo>, String> {
    if let Some((_, error)) = answers.failed.as_ref().filter(|(at, _)| now.duration_since(*at) < SHARED_ANSWER) {
        return Err(error.clone());
    }
    answers.found.retain(|(_, at, _)| now.duration_since(*at) < SHARED_ANSWER);
    let mut missing: Vec<u64> = ids
        .iter()
        .copied()
        .filter(|id| !answers.found.iter().any(|(known, ..)| known == id))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if !missing.is_empty() {
        let found = fetch(&missing).inspect_err(|error| answers.failed = Some((now, error.clone())))?;
        answers.failed = None;
        answers.found.extend(
            missing
                .into_iter()
                .map(|id| (id, now, found.iter().find(|info| info.id == id).cloned())),
        );
    }
    Ok(answers
        .found
        .iter()
        .filter(|(id, ..)| ids.contains(id))
        .filter_map(|(_, _, info)| info.clone())
        .collect())
}

/// Of `ids` (the mods the server loads), those with a newer Windows server file waiting and those
/// CurseForge no longer offers. Anything unknown counts as nothing waiting, never as an update.
/// One look at a server's mods: the updates waiting, and the file ids its library shows installed.
#[derive(Debug, Default)]
pub struct ModScan {
    pub updates: Vec<ModUpdate>,
    pub installed: HashMap<u64, u64>,
    /// The newest released Windows server file CurseForge offers now, per mod.
    pub offered: HashMap<u64, u64>,
    /// The mods CurseForge was asked about this time: empty when every answer was already at hand.
    pub asked: Vec<u64>,
}

/// The mods whose folders are in `dir`.
fn folder_ids(dir: &std::path::Path) -> std::io::Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(id) = mod_id_of(&path) else { continue };
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !crate::paths::is_reparse(&metadata) => ids.push(id),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(ids)
}

/// Only retain installed file IDs in the startup record.
pub(crate) fn startup_file_ids(server: &Server) -> Option<HashMap<u64, u64>> {
    Some(
        installed_files(server)
            .ok()?
            .into_iter()
            .map(|(id, item)| (id, item.file))
            .collect(),
    )
}

/// A library or mods folder that can't be read is an error, never "nothing installed".
fn installed_files(server: &Server) -> Result<HashMap<u64, Downloaded>, String> {
    let library =
        crate::ini::read_text(&library_path(server)).map_err(|error| format!("the game's mod library couldn't be opened: {error}"))?;
    let parsed: serde_json::Value = serde_json::from_str(library.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("the game's mod library couldn't be read: {error}"))?;
    if !parsed["installedMods"].is_array() {
        return Err("the game's mod library has no list of installed mods".into());
    }
    let folders = folder_ids(&server.mods_dir()).map_err(|error| format!("the mods folder couldn't be read: {error}"))?;
    // A record with no folder is a mod whose files were deleted, which the server fetches again.
    Ok(downloaded_files(&library)
        .into_iter()
        .filter(|(id, _)| folders.contains(id))
        .collect())
}

/// The mods with a folder in this install, each with the file ID the game recorded, or None when it recorded none.
/// Reads the disk only. An install that has never had a mod is empty; one that can't be read is an error.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn inventory(server: &Server) -> Result<HashMap<u64, Option<u64>>, String> {
    if server.folder.trim().is_empty() {
        return Err("no install folder is set".into());
    }
    let folders = match folder_ids(&server.mods_dir()) {
        Ok(folders) => folders,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(format!("the mods folder couldn't be read: {error}")),
    };
    if folders.is_empty() {
        return Ok(HashMap::new());
    }
    let installed = installed_files(server)?;
    Ok(folders
        .into_iter()
        .map(|id| (id, installed.get(&id).map(|have| have.file).filter(|file| *file > 0)))
        .collect())
}

/// What one CurseForge file says about another mod. `kind` is CurseForge's FileRelationType: 2 optional,
/// 3 required and 5 incompatible.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) struct Relation {
    #[serde(rename = "modId")]
    pub(crate) mod_id: u64,
    #[serde(rename = "relationType")]
    pub(crate) kind: u8,
}

#[derive(Deserialize)]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
struct RelatedFile {
    id: u64,
    /// None when the reply leaves it out, which says nothing about what the file needs.
    #[serde(default)]
    dependencies: Option<Vec<Relation>>,
}

/// The relations CurseForge lists for exactly these installed files, by file ID. A file it doesn't answer for is
/// left out, never taken to need nothing. Asks the network, so only when the operator does.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn file_relations(key: &str, files: &[u64]) -> Result<HashMap<u64, Vec<Relation>>, String> {
    #[derive(Deserialize)]
    struct FilesReply {
        data: Vec<RelatedFile>,
    }
    // The same wait as the update checks keep after CurseForge turned one away.
    if let Some((_, error)) = crate::engine::lock(&ANSWERS)
        .for_key(key)
        .failed
        .as_ref()
        .filter(|(at, _)| at.elapsed() < SHARED_ANSWER)
    {
        return Err(error.clone());
    }
    let (api, key) = connection(key)?;
    let mut unique = files.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let mut found = HashMap::new();
    for files in unique.chunks(MODS_PER_REQUEST) {
        let reply: FilesReply = keyed(crate::net::http().post(format!("{api}/mods/files")), key)
            .send_json(serde_json::json!({ "fileIds": files }))
            .map_err(api_error)?
            .body_mut()
            .read_json()
            .map_err(|e| e.to_string())?;
        found.extend(reply.data.into_iter().filter_map(|file| Some((file.id, file.dependencies?))));
    }
    Ok(found)
}

/// A server's own mods, and as many of `others` as fit in the requests they need anyway. More would add a
/// request, and one failing request fails the whole look, so this server would lose an answer it used to get.
fn with_others(ids: &[u64], others: &[u64]) -> Vec<u64> {
    let mut wanted = ids.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let room = wanted.len().div_ceil(MODS_PER_REQUEST).max(1) * MODS_PER_REQUEST;
    for id in others {
        if wanted.len() >= room {
            break;
        }
        if !wanted.contains(id) {
            wanted.push(*id);
        }
    }
    wanted
}

/// What a server's look asks about: other servers' mods ride along only on a request it needs anyway, so a
/// failure over their mods can't cost it an answer it already has.
fn wanted_now(answers: &Answers, ids: &[u64], every: &[u64], now: Instant) -> Vec<u64> {
    let fresh = |id: &u64| {
        answers
            .found
            .iter()
            .any(|(known, at, _)| known == id && now.duration_since(*at) < SHARED_ANSWER)
    };
    if ids.iter().all(fresh) {
        ids.to_vec()
    } else {
        with_others(ids, every)
    }
}

/// `every` is all the mods running servers load: any of them without a recent answer is asked about in the
/// same request, so the other servers' checks cost nothing.
pub fn waiting_updates(key: &str, server: &Server, ids: &[u64], every: &[u64]) -> Result<ModScan, String> {
    // Read first, so CurseForge isn't asked when the answer couldn't be used.
    let installed = installed_files(server)?;
    let mut asked = Vec::new();
    // Held through the request: only one mod check runs at a time, and the others want its answer.
    let mut cache = crate::engine::lock(&ANSWERS);
    let answers = cache.for_key(key);
    let now = Instant::now();
    let wanted = wanted_now(answers, ids, every, now);
    let found = shared_by_id(answers, &wanted, now, |wanted| {
        asked = wanted.to_vec();
        by_id(key, wanted)
    })?;
    let info = |id: &u64| found.iter().find(|info| info.id == *id);
    let updates = ids.iter().filter_map(|id| mod_update(*id, installed.get(id), info(id))).collect();
    let offered = ids
        .iter()
        .filter_map(|id| {
            info(id)
                .filter(|info| info.available)
                .and_then(released_server_file)
                .map(|file| (*id, file.id))
        })
        .collect();
    Ok(ModScan {
        updates,
        installed: installed
            .into_iter()
            .filter(|(_, have)| have.file > 0)
            .map(|(id, have)| (id, have.file))
            .collect(),
        offered,
        asked,
    })
}

/// A server only fetches mod updates as it starts if it's left to manage its own mods.
pub fn updates_text(count: usize, eligible: usize, fetches: bool) -> String {
    let found = if count == 1 {
        "1 mod has an update.".to_string()
    } else {
        format!("{count} mods have updates.")
    };
    if !fetches {
        format!("{found} This server's launch options don't let it fetch mods.")
    } else if eligible == count {
        format!("{found} Each affected mod has a newer full release eligible at next start.")
    } else if eligible > 0 {
        format!("{found} {eligible} have newer full releases eligible at next start.")
    } else {
        format!("{found} None are confirmed eligible to download at next start.")
    }
}

/// A download count short enough to read at a glance.
pub fn short_count(count: f64) -> String {
    if count >= 1_000_000.0 {
        format!("{:.1}M", count / 1_000_000.0)
    } else if count >= 1000.0 {
        format!("{:.1}k", count / 1000.0)
    } else {
        format!("{count:.0}")
    }
}

/// Compact binary units for cards, search and disk totals. The feed uses zero
/// when it has no size. Round once and promote a value that rounds to 1024.
pub fn size_text(bytes: u64) -> String {
    match bytes {
        0 => return "Size unavailable".into(),
        1 => return "1 byte".into(),
        2..=1023 => return format!("{bytes} bytes"),
        _ => {}
    }
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut power = bytes.ilog2() / 10;
    let scale = 1_u128 << (10 * power);
    let mut tenths = (u128::from(bytes) * 10 + scale / 2) / scale;
    if tenths == 10_240 {
        power += 1;
        tenths = 10;
    }
    let unit = UNITS[power as usize];
    match tenths % 10 {
        0 => format!("{} {unit}", tenths / 10),
        decimal => format!("{}.{decimal} {unit}", tenths / 10),
    }
}

fn short_date(text: &str) -> String {
    date_of(text)
        .and_then(|stamp| chrono::DateTime::<chrono::Utc>::from_timestamp(stamp, 0))
        .map_or_else(
            || "unknown".to_string(),
            |date| date.with_timezone(&chrono::Local).format("%b %d, %Y").to_string(),
        )
}

/// Works out the strings a result card shows, once when the results arrive rather than on every frame.
fn fill(found: &mut ModInfo) {
    found.details = details(found);
    let file = server_file(found).or_else(|| latest_file(found));
    let line = format!(
        "{} downloads{FACT_GAP}{}",
        short_count(found.downloads),
        size_text(file.map_or(0, |f| f.size))
    );
    found.line = found
        .authors
        .first()
        .map_or_else(|| line.clone(), |author| format!("By {}{FACT_GAP}{line}", author.name));
}

fn details(found: &ModInfo) -> String {
    let file = server_file(found).or_else(|| latest_file(found));
    let categories: Vec<&str> = found.categories.iter().map(|c| c.name.as_str()).collect();
    let versions = file
        .map(|f| f.versions.join(", "))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let updated = file.map_or_else(|| "unknown".to_string(), |f| short_date(&f.date));
    let categories = if categories.is_empty() {
        "none".to_string()
    } else {
        categories.join(", ")
    };
    [
        format!("Mod ID {}", found.id),
        format!("Categories: {categories}"),
        format!("Updated {updated}"),
        format!("Created {}", short_date(&found.created)),
        format!("Game version: {versions}"),
    ]
    .join(FACT_GAP)
}

/// CurseForge can't leave categories out of a search, so that happens here.
fn without_excluded(found: Vec<ModInfo>, excluded: &[u64]) -> Vec<ModInfo> {
    found
        .into_iter()
        .filter(|m| !m.categories.iter().any(|c| excluded.contains(&c.id)))
        .collect()
}

/// A mod's picture as width, height and RGBA pixels.
pub type Picture = (usize, usize, Vec<u8>);

/// Match the HTTP client's per-host connection budget.
pub const PICTURE_WORKERS: usize = 4;
/// Cap the number of cached PNGs kept between sessions.
const KEPT_PICTURES: usize = 1000;
/// The cache is trimmed again after this many pictures are asked for.
const TIDY_EVERY: usize = 200;

fn picture_cache() -> PathBuf {
    crate::config::data_dir().join("cache").join("mod-pictures")
}

/// The file a picture is kept in. It names the link too, so a mod that changes its picture fetches the new one.
fn cached_name(id: u64, url: &str) -> String {
    // FNV-1a: stable between versions and runs, unlike the standard hasher.
    let hash = url
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{id}-{hash:016x}.png")
}

/// A mod's picture: read from disk when it was fetched before, otherwise downloaded, shrunk to the
/// shown size and kept for next time.
pub fn picture(id: u64, url: &str) -> Option<Picture> {
    // Tidied at the first picture and again every so many, as a long session keeps adding files.
    static ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = picture_cache();
    if ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed).is_multiple_of(TIDY_EVERY) {
        keep_newest(&dir, KEPT_PICTURES);
    }
    picture_in(&dir, id, url, thumbnail)
}

fn picture_in(dir: &std::path::Path, id: u64, url: &str, download: impl FnOnce(&str) -> Option<image::RgbaImage>) -> Option<Picture> {
    let file = dir.join(cached_name(id, url));
    let kept = fs::read(&file)
        .ok()
        .and_then(|bytes| image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok());
    let picture = match kept {
        Some(kept) => kept.to_rgba8(),
        None => {
            let fresh = download(url)?;
            // A unique temporary name per worker, so concurrent picture fetches never race on one file.
            let part = part_path(&file);
            let saved = fs::create_dir_all(dir).is_ok()
                && fresh.save_with_format(&part, image::ImageFormat::Png).is_ok()
                && fs::rename(&part, &file).is_ok();
            if !saved {
                let _ = fs::remove_file(&part);
            }
            fresh
        }
    };
    Some((picture.width() as usize, picture.height() as usize, picture.into_raw()))
}

/// Removes all but the `keep` most recently written pictures, so browsing many mods can't fill the disk.
fn keep_newest(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_unstable_by_key(|file| std::cmp::Reverse(file.0));
    for (_, path) in files.drain(keep..) {
        let _ = fs::remove_file(path);
    }
}

fn mod_asset_host(host: &str) -> bool {
    ["forgecdn.net", "curseforge.com", "cursecdn.com"]
        .iter()
        .any(|domain| host == *domain || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.')))
}

/// Fetch a bounded preview from a permitted image host.
fn thumbnail(url: &str) -> Option<image::RgbaImage> {
    let bytes = crate::net::asset_get(url, mod_asset_host, REQUEST_LIMIT)
        .ok()?
        .body_mut()
        .with_config()
        .limit(MAX_PICTURE)
        .read_to_vec()
        .ok()?;
    decode_thumbnail(&bytes)
}

/// Reads a downloaded picture and shrinks it. A small file can claim huge pixel dimensions, so those are capped.
fn decode_thumbnail(bytes: &[u8]) -> Option<image::RgbaImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PICTURE_SIDE);
    limits.max_image_height = Some(MAX_PICTURE_SIDE);
    limits.max_alloc = Some(MAX_PICTURE_MEMORY);
    reader.limits(limits);
    Some(reader.decode().ok()?.thumbnail(THUMBNAIL, THUMBNAIL).to_rgba8())
}

/// Runs `fetch` over `items` on up to `workers` threads, starting them in the order given so the top
/// rows fill first, and hands each result to `done` as it arrives. Everything stops once `done`
/// returns false, such as when the window has closed.
pub fn fetch_in_order<T, R>(
    items: Vec<T>,
    workers: usize,
    fetch: impl Fn(T) -> Option<R> + Send + Sync + 'static,
    done: impl Fn(R) -> bool + Send + Sync + 'static,
) -> Vec<std::thread::JoinHandle<()>>
where
    T: Send + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let threads = workers.clamp(1, items.len().max(1));
    let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(items)));
    let work = Arc::new((fetch, done, AtomicBool::new(false)));
    (0..threads)
        .map(|_| {
            let (queue, work) = (queue.clone(), work.clone());
            std::thread::spawn(move || {
                let (fetch, done, stopped) = &*work;
                while !stopped.load(Ordering::Relaxed) {
                    let Some(item) = queue.lock().ok().and_then(|mut q| q.pop_front()) else {
                        return;
                    };
                    if let Some(result) = fetch(item) {
                        if !done(result) {
                            stopped.store(true, Ordering::Relaxed);
                        }
                    }
                }
            })
        })
        .collect()
}

/// Mods with files on disk that this server's list doesn't include.
pub fn found_on_disk(server: &Server) -> Result<Vec<u64>, String> {
    if server.folder.trim().is_empty() {
        return Err("Choose an install folder before looking for mods on disk.".into());
    }
    let mut ids = folder_ids(&server.mods_dir()).map_err(|error| format!("Could not read the mods folder for {}. {error}", server.name))?;
    ids.retain(|id| !server.mods.contains(id));
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

pub fn categories(key: &str) -> Result<Vec<Category>, String> {
    get(key, "/categories", &[])
}

fn mod_id_of(folder: &std::path::Path) -> Option<u64> {
    folder.file_name()?.to_str()?.split('_').next()?.parse().ok()
}

/// The mod folders to delete from. A server with no full folder path would otherwise read a mods
/// folder relative to wherever the app was started, and a link anywhere on the way to the mods
/// folder would lead the deleting into someone else's files, so none is followed out of the server's folder.
fn own_mod_folders(server: &Server) -> Result<Vec<PathBuf>, String> {
    if let Some(problem) = mods_folder_problem(server) {
        return Err(format!("the mods folder can't be used, as {problem}"));
    }
    folders_to_clean(&server.mods_dir()).map_err(|error| format!("the mods folder couldn't be read ({error})"))
}

/// Every mod the server needs on disk: its list, and what it launches with.
pub fn needed_mods(server: &Server) -> Vec<u64> {
    // The map, broadcast and event mods are used at launch without being on the list, and launch
    // options can name more, read as the launch reads them.
    let mut keep = crate::launch::effective(server).mods;
    keep.extend(server.events.iter().filter_map(crate::events::EventRule::mod_id));
    keep.extend(server.manual_event_mod);
    keep.extend(server.map_mod);
    keep.extend(&server.mods);
    keep
}

#[derive(Debug, Default)]
pub struct Cleanup {
    pub removed: Vec<PathBuf>,
    pub failures: Vec<(PathBuf, std::io::Error)>,
}

fn delete_folders(folders: impl IntoIterator<Item = PathBuf>, mut delete: impl FnMut(&std::path::Path) -> std::io::Result<()>) -> Cleanup {
    let mut result = Cleanup::default();
    for path in folders {
        match delete(&path) {
            Ok(()) => result.removed.push(path),
            Err(error) => result.failures.push((path, error)),
        }
    }
    result
}

/// Deletes only unused mod folders, including protection for mods another profile on this install needs.
pub fn clean_folder(server: &Server, others: &[u64]) -> Result<Cleanup, String> {
    let folders = folders_to_change(server)?;
    let keep = needed_mods(server);
    let unused = folders
        .into_iter()
        .filter(|p| mod_id_of(p).is_some_and(|id| !keep.contains(&id) && !others.contains(&id)));
    let result = delete_folders(unused, |path| fs::remove_dir_all(path));
    tidy_library(server, &result.failures);
    Ok(result)
}

/// The mod folders a clean or reset may delete from, once both places it changes, the mods folder and
/// the game's library, are checked to be this server's own. Err says why nothing may be touched. With
/// no mods folder at all, there's nothing to delete, and only the library is checked.
fn folders_to_change(server: &Server) -> Result<Vec<PathBuf>, String> {
    // Only a folder that isn't there has nothing to delete. One that can't be looked at may hold
    // every mod, so that's an error, not an empty folder.
    let exists = match fs::symlink_metadata(server.mods_dir()) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("the mods folder couldn't be read ({error})")),
    };
    if let Some(problem) = library_problem(server) {
        return Err(problem);
    }
    if exists {
        own_mod_folders(server)
    } else {
        Ok(Vec::new())
    }
}

/// Deletes only files the effective launch can fetch again. Manual, disabled, unloaded and
/// sibling-owned copies are not candidates.
pub fn reset_all(server: &Server, others: &[u64]) -> Result<(usize, usize), String> {
    let (ids, _) = crate::launch::managed_mods(&crate::launch::arguments(server))
        .ok_or("This server's launch options don't let it fetch mods, so the files wouldn't come back.")?;
    reset_folders(server, others, |id| ids.contains(&id))
}

/// Intentional removal is not a promise to redownload.
pub fn remove_all(server: &Server, others: &[u64]) -> Result<(usize, usize), String> {
    reset_folders(server, others, |_| true)
}

fn reset_folders(server: &Server, others: &[u64], choose: impl Fn(u64) -> bool) -> Result<(usize, usize), String> {
    let folders = folders_to_change(server)?
        .into_iter()
        .filter(|p| mod_id_of(p).is_some_and(|id| choose(id) && !others.contains(&id)));
    let result = delete_folders(folders, |path| fs::remove_dir_all(path));
    if !result.removed.is_empty() || !result.failures.is_empty() {
        tidy_library(server, &result.failures);
    }
    Ok((result.removed.len(), result.failures.len()))
}

/// Folders a clean start would delete: the mod folders directly inside the mods folder, never
/// anything else and never a link that points somewhere else.
/// A folder that isn't there has none; one that can't be read is an error, not an empty folder.
fn folders_to_clean(dir: &std::path::Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut folders = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !crate::paths::is_reparse(&meta) && mod_id_of(&path).is_some() {
            folders.push(path);
        }
    }
    folders.sort();
    Ok(folders)
}

/// Why the mods folder can't be trusted for a clean start, or None when it sits where this server keeps it.
fn mods_folder_problem(server: &Server) -> Option<String> {
    let mods = server.mods_dir();
    if server.folder.trim().is_empty() || !std::path::Path::new(&server.folder).is_absolute() {
        return Some("this server has no full folder path set".into());
    }
    // Resolved as `library_problem` resolves the library, so the two can't disagree about a junction.
    let (Ok(folder), Ok(real)) = (
        crate::paths::resolve(std::path::Path::new(&server.folder)),
        crate::paths::resolve(&mods),
    ) else {
        return Some("its location can't be checked".into());
    };
    let named = |path: &std::path::Path, name: &str| path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name));
    let parent_named = real.parent().is_some_and(|p| named(p, "Mods"));
    let inside = crate::paths::ensure_inside(&mods, std::path::Path::new(&server.folder)).is_ok();
    if folder.parent().is_none() || !inside || !named(&real, "83374") || !parent_named {
        return Some("it isn't inside this server's own folder".into());
    }
    None
}

/// Why the game's library can't be trusted as this server's own, or None when it is. The library
/// is in `ModsUserData`, apart from the mods folder, so it's checked on its own: it, and every
/// folder on the way to it, must be in the server's folder on disk, not led elsewhere by a junction.
fn library_problem(server: &Server) -> Option<String> {
    let folder = std::path::Path::new(&server.folder);
    if server.folder.trim().is_empty() || !folder.is_absolute() {
        return Some("this server has no full folder path set".into());
    }
    let inside = crate::paths::ensure_inside(&library_path(server), folder);
    inside
        .err()
        .map(|_| "the game's library file isn't inside this server's own folder".into())
}

/// Clean only the copies that this launch can fetch again. Keep records of everything left in place.
pub fn clean_before_start(server: &Server, others: &[u64]) -> Result<usize, String> {
    let (removed, failed) = reset_all(server, others)?;
    if failed == 0 {
        Ok(removed)
    } else {
        Err(format!("{removed} cleared, but {failed} mod folders could not be deleted"))
    }
}

/// Options controlling how mods are copied from one server to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModCopyOptions {
    /// `false` = Merge (keep target's existing mods, order and flags; append missing source mods).
    /// `true` = Replace (target's list and flags match the selected source mods in source order).
    pub replace: bool,
    /// Include mods marked passive on the source server.
    pub include_passive: bool,
    /// Include mods marked disabled (off) on the source server.
    pub include_disabled: bool,
    /// Include mods marked in dev mode on the source server.
    pub include_dev: bool,
}

impl Default for ModCopyOptions {
    fn default() -> Self {
        Self {
            replace: false,
            include_passive: true,
            include_disabled: true,
            include_dev: true,
        }
    }
}

/// Bind the reviewed list, order, flags and names to both permanent IDs and the exact filters.
/// The desktop and the remote client use the same public profile fields as the host.
pub(crate) fn mod_copy_revision(source: &Server, target: &Server, options: ModCopyOptions) -> String {
    fn inputs(server: &Server) -> impl serde::Serialize + '_ {
        (
            &server.endpoint,
            &server.mods,
            &server.disabled_mods,
            &server.passive_mods,
            &server.dev_mods,
            &server.mod_names,
        )
    }
    let plan = (
        inputs(source),
        inputs(target),
        options.replace,
        options.include_passive,
        options.include_disabled,
        options.include_dev,
    );
    crate::host::sha256_hex(&serde_json::to_vec(&plan).expect("mod lists serialize to JSON"))
}

/// One mod entry in a copy preview with its cached name and flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModCopyItem {
    pub id: u64,
    pub name: Option<String>,
    pub disabled: bool,
    pub passive: bool,
    pub dev: bool,
}

/// What copying mods from one server to another would do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModCopyPreview {
    /// Mods from source that will be added to target (in source order).
    pub added: Vec<ModCopyItem>,
    /// Mods already on target that remain on target (target order/flags for Merge; source order/flags for Replace).
    pub kept: Vec<ModCopyItem>,
    /// Mods currently on target that will be removed (only non-empty when `replace == true` and `selected_count > 0`).
    pub removed: Vec<ModCopyItem>,
    /// Source mods excluded by `include_passive` / `include_disabled` / `include_dev` (in source order).
    pub skipped: Vec<ModCopyItem>,
    /// Count of deduplicated positive source mods matching `options`.
    pub selected_count: usize,
    /// Whether applying the copy would change the target's mod list, order, flags, or cached names.
    pub would_change: bool,
}

struct ModCopyPlan {
    preview: ModCopyPreview,
    mods: Vec<u64>,
    disabled_mods: Vec<u64>,
    passive_mods: Vec<u64>,
    dev_mods: Vec<u64>,
    mod_names: std::collections::BTreeMap<u64, String>,
}

fn cached_mod_name(server: &Server, id: u64) -> Option<String> {
    server.mod_names.get(&id).filter(|name| !name.trim().is_empty()).cloned()
}

fn unique_positive_ids(ids: &[u64]) -> Vec<u64> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    ids.iter().copied().filter(|id| *id > 0 && seen.insert(*id)).collect()
}

fn normalized_flag_ids(flags: &[u64], valid: &std::collections::HashSet<u64>) -> Vec<u64> {
    let mut seen = std::collections::HashSet::with_capacity(flags.len());
    flags.iter().copied().filter(|id| valid.contains(id) && seen.insert(*id)).collect()
}

fn same_id_set(a: &[u64], b: &[u64]) -> bool {
    let sa: std::collections::HashSet<u64> = a.iter().copied().collect();
    let sb: std::collections::HashSet<u64> = b.iter().copied().collect();
    sa == sb && a.len() == sa.len() && b.len() == sb.len()
}

fn plan_mod_copy(source: &Server, target: &Server, options: ModCopyOptions) -> ModCopyPlan {
    use std::collections::{BTreeMap, HashSet};

    let source_ids = unique_positive_ids(&source.mods);
    let source_disabled: HashSet<u64> = source.disabled_mods.iter().copied().collect();
    let source_passive: HashSet<u64> = source.passive_mods.iter().copied().collect();
    let source_dev: HashSet<u64> = source.dev_mods.iter().copied().collect();

    let mut selected = Vec::with_capacity(source_ids.len());
    let mut skipped = Vec::new();
    for id in source_ids {
        let disabled = source_disabled.contains(&id);
        let passive = source_passive.contains(&id);
        let dev = source_dev.contains(&id);
        let item = ModCopyItem {
            id,
            name: cached_mod_name(source, id),
            disabled,
            passive,
            dev,
        };
        if (!passive || options.include_passive) && (!disabled || options.include_disabled) && (!dev || options.include_dev) {
            selected.push(item);
        } else {
            skipped.push(item);
        }
    }

    let target_ids = unique_positive_ids(&target.mods);
    let target_set: HashSet<u64> = target_ids.iter().copied().collect();
    let target_disabled_list = normalized_flag_ids(&target.disabled_mods, &target_set);
    let target_passive_list = normalized_flag_ids(&target.passive_mods, &target_set);
    let target_dev_list = normalized_flag_ids(&target.dev_mods, &target_set);
    let target_disabled: HashSet<u64> = target_disabled_list.iter().copied().collect();
    let target_passive: HashSet<u64> = target_passive_list.iter().copied().collect();
    let target_dev: HashSet<u64> = target_dev_list.iter().copied().collect();

    let selected_count = selected.len();
    if selected_count == 0 {
        let kept = target_ids
            .iter()
            .copied()
            .map(|id| ModCopyItem {
                id,
                name: cached_mod_name(target, id),
                disabled: target_disabled.contains(&id),
                passive: target_passive.contains(&id),
                dev: target_dev.contains(&id),
            })
            .collect();
        return ModCopyPlan {
            preview: ModCopyPreview {
                added: Vec::new(),
                kept,
                removed: Vec::new(),
                skipped,
                selected_count: 0,
                would_change: false,
            },
            mods: target.mods.clone(),
            disabled_mods: target.disabled_mods.clone(),
            passive_mods: target.passive_mods.clone(),
            dev_mods: target.dev_mods.clone(),
            mod_names: target.mod_names.clone(),
        };
    }

    let selected_set: HashSet<u64> = selected.iter().map(|item| item.id).collect();
    let (next_mods, next_disabled, next_passive, next_dev, next_names, added, kept, removed) = if options.replace {
        let mut next_mods = Vec::with_capacity(selected_count);
        let mut next_disabled = Vec::new();
        let mut next_passive = Vec::new();
        let mut next_dev = Vec::new();
        let mut next_names = BTreeMap::new();
        let mut added = Vec::new();
        let mut kept = Vec::new();
        for item in &selected {
            next_mods.push(item.id);
            if item.disabled {
                next_disabled.push(item.id);
            }
            if item.passive {
                next_passive.push(item.id);
            }
            if item.dev {
                next_dev.push(item.id);
            }
            let resolved_name = item.name.clone().or_else(|| cached_mod_name(target, item.id));
            if let Some(name) = &resolved_name {
                next_names.insert(item.id, name.clone());
            }
            let entry = ModCopyItem {
                id: item.id,
                name: resolved_name,
                disabled: item.disabled,
                passive: item.passive,
                dev: item.dev,
            };
            if target_set.contains(&item.id) {
                kept.push(entry);
            } else {
                added.push(entry);
            }
        }
        let removed = target_ids
            .iter()
            .copied()
            .filter(|id| !selected_set.contains(id))
            .map(|id| ModCopyItem {
                id,
                name: cached_mod_name(target, id),
                disabled: target_disabled.contains(&id),
                passive: target_passive.contains(&id),
                dev: target_dev.contains(&id),
            })
            .collect();
        (next_mods, next_disabled, next_passive, next_dev, next_names, added, kept, removed)
    } else {
        let mut next_mods = target_ids.clone();
        let mut next_disabled = target_disabled_list;
        let mut next_passive = target_passive_list;
        let mut next_dev = target_dev_list;
        let mut next_names = target.mod_names.clone();
        let mut added = Vec::new();
        for item in &selected {
            if target_set.contains(&item.id) {
                if let Some(name) = &item.name {
                    next_names.insert(item.id, name.clone());
                }
                continue;
            }
            next_mods.push(item.id);
            if item.disabled {
                next_disabled.push(item.id);
            }
            if item.passive {
                next_passive.push(item.id);
            }
            if item.dev {
                next_dev.push(item.id);
            }
            if let Some(name) = &item.name {
                next_names.insert(item.id, name.clone());
            }
            added.push(item.clone());
        }
        let kept = target_ids
            .iter()
            .copied()
            .map(|id| ModCopyItem {
                id,
                name: next_names
                    .get(&id)
                    .filter(|n| !n.trim().is_empty())
                    .cloned()
                    .or_else(|| cached_mod_name(target, id)),
                disabled: target_disabled.contains(&id),
                passive: target_passive.contains(&id),
                dev: target_dev.contains(&id),
            })
            .collect();
        (
            next_mods,
            next_disabled,
            next_passive,
            next_dev,
            next_names,
            added,
            kept,
            Vec::new(),
        )
    };

    let would_change = next_mods != target.mods
        || !same_id_set(&next_disabled, &target.disabled_mods)
        || !same_id_set(&next_passive, &target.passive_mods)
        || !same_id_set(&next_dev, &target.dev_mods)
        || next_names != target.mod_names;

    ModCopyPlan {
        preview: ModCopyPreview {
            added,
            kept,
            removed,
            skipped,
            selected_count,
            would_change,
        },
        mods: next_mods,
        disabled_mods: next_disabled,
        passive_mods: next_passive,
        dev_mods: next_dev,
        mod_names: next_names,
    }
}

/// Computes the exact diff preview for copying mods from `source` to `target` without mutating either server.
pub fn preview_mod_copy(source: &Server, target: &Server, options: ModCopyOptions) -> ModCopyPreview {
    plan_mod_copy(source, target, options).preview
}

/// Applies a mod copy from `source` to `target` according to `options` and returns its preview/diff summary.
/// When no source mods match `options` (`selected_count == 0`), `target` is left untouched.
pub fn copy_mods_into(source: &Server, target: &mut Server, options: ModCopyOptions) -> ModCopyPreview {
    let plan = plan_mod_copy(source, target, options);
    if plan.preview.selected_count > 0 && plan.preview.would_change {
        target.mods = plan.mods;
        target.disabled_mods = plan.disabled_mods;
        target.passive_mods = plan.passive_mods;
        target.dev_mods = plan.dev_mods;
        target.mod_names = plan.mod_names;
    }
    plan.preview
}

/// Merge preserves existing choices for shared mods. Replace starts with an empty list.
pub fn sync_into(source: &Server, target: &mut Server, replace: bool) {
    // Even explicit synchronization must never double as a clear-all command.
    if !source.mods.iter().any(|id| *id > 0) {
        return;
    }
    if replace {
        target.clear_mods();
    }
    for id in unique_positive_ids(&source.mods) {
        if target.mods.contains(&id) {
            // Refresh shared names without overwriting the target's flags.
            if let Some(name) = cached_mod_name(source, id) {
                target.mod_names.insert(id, name);
            }
            continue;
        }
        target.mods.push(id);
        if let Some(name) = cached_mod_name(source, id) {
            target.mod_names.entry(id).or_insert(name);
        }
        for (from, to) in [
            (&source.disabled_mods, &mut target.disabled_mods),
            (&source.passive_mods, &mut target.passive_mods),
            (&source.dev_mods, &mut target.dev_mods),
        ] {
            if from.contains(&id) && !to.contains(&id) {
                to.push(id);
            }
        }
    }
}

/// Bytes on disk for each of the server's mods, reading the mods folder once rather than once per mod.
/// Stops with what it has once `stopped` says the answer is no longer wanted.
pub fn installed_sizes(server: &Server, stopped: impl Fn() -> bool) -> HashMap<u64, u64> {
    let mut sizes = HashMap::new();
    for path in fs::read_dir(server.mods_dir()).into_iter().flatten().flatten().map(|e| e.path()) {
        if stopped() {
            break;
        }
        if let Some(id) = mod_id_of(&path).filter(|id| server.mods.contains(id)) {
            *sizes.entry(id).or_insert(0) += crate::process::folder_size(&path);
        }
    }
    sizes
}

// Several mods at once, and saving mod files to a folder.

/// One change applied to every mod picked in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bulk {
    On,
    Off,
    Passive,
    Normal,
    Remove,
}

/// Applies `bulk` to the picked mods that are on the server, keeping the list order, and says how
/// many it changed. Removing drops the same records as the row's own Remove button.
pub fn apply_bulk(server: &mut Server, picked: &[u64], bulk: Bulk) -> usize {
    use std::collections::HashSet;
    // Sets, as thousands of picked mods against a list that long would be a loop inside a loop.
    let picked: HashSet<u64> = picked.iter().copied().collect();
    let ids: Vec<u64> = server.mods.iter().copied().filter(|id| picked.contains(id)).collect();
    let chosen: HashSet<u64> = ids.iter().copied().collect();
    match bulk {
        Bulk::On => server.disabled_mods.retain(|m| !chosen.contains(m)),
        Bulk::Off => {
            let mut have: HashSet<u64> = server.disabled_mods.iter().copied().collect();
            server.disabled_mods.extend(ids.iter().copied().filter(|id| have.insert(*id)));
        }
        Bulk::Passive => {
            let mut have: HashSet<u64> = server.passive_mods.iter().copied().collect();
            server.passive_mods.extend(ids.iter().copied().filter(|id| have.insert(*id)));
        }
        Bulk::Normal => server.passive_mods.retain(|m| !chosen.contains(m)),
        Bulk::Remove => {
            server.mods.retain(|m| !chosen.contains(m));
            server.disabled_mods.retain(|m| !chosen.contains(m));
            server.passive_mods.retain(|m| !chosen.contains(m));
            server.dev_mods.retain(|m| !chosen.contains(m));
        }
    }
    ids.len()
}

/// Every mod in `shown` that isn't picked, for the Invert button.
pub fn inverted(shown: &[u64], picked: &std::collections::HashSet<u64>) -> std::collections::HashSet<u64> {
    shown.iter().copied().filter(|id| !picked.contains(id)).collect()
}

// Favourites, search history, collections, the details window and the Markdown list.

/// Results of a favourites lookup, in the order requested.
pub struct FavouriteLookup {
    pub found: Vec<ModInfo>,
    pub queued: Vec<u64>,
    pub missing: Vec<u64>,
}

pub fn lookup(key: &str, ids: &[u64]) -> Result<FavouriteLookup, String> {
    let (found, queued) = manual_lookup(key, ids, public_mod)?;
    Ok(favourite_lookup(ids, found, queued))
}

fn favourite_lookup(ids: &[u64], mut found: Vec<ModInfo>, queued: Vec<u64>) -> FavouriteLookup {
    found.retain(|m| m.available);
    let missing = ids
        .iter()
        .copied()
        .filter(|id| !queued.contains(id) && !found.iter().any(|m| m.id == *id))
        .collect();
    found.sort_by_key(|m| ids.iter().position(|id| *id == m.id).unwrap_or(usize::MAX));
    found.iter_mut().for_each(fill);
    FavouriteLookup { found, queued, missing }
}

/// Stars or unstars a mod and says whether it is now a favourite.
pub fn toggle_favourite(list: &mut Vec<u64>, id: u64) -> bool {
    match list.iter().position(|m| *m == id) {
        Some(at) => {
            list.remove(at);
            false
        }
        None => {
            list.push(id);
            true
        }
    }
}

/// The name of a sort, as the sort box shows it.
pub fn sort_name(sort: u32) -> &'static str {
    SORTS.iter().find(|(id, _)| *id == sort).map_or("Relevancy", |(_, name)| name)
}

/// The quick picks next to the search box: a label and the sort it picks.
pub const QUICK_PICKS: [(&str, u32); 3] = [("Featured", 1), ("Popular", 2), ("Recently updated", 3)];

/// Remembers a search at the front of the history. A search with the same words (any case) and sort
/// replaces the older one, and only the newest `kept` stay.
pub fn record_search(history: &mut Vec<crate::config::ModSearch>, term: &str, sort: u32, results: u32, kept: usize) {
    let term = term.trim();
    let same = term.to_lowercase();
    history.retain(|h| !(h.term.trim().to_lowercase() == same && h.sort == sort));
    history.insert(
        0,
        crate::config::ModSearch {
            term: term.to_string(),
            sort,
            results,
        },
    );
    history.truncate(kept);
}

/// What a remembered search is called: its words, or for a blank search the quick pick or sort it used.
pub fn search_label(term: &str, sort: u32) -> String {
    let term = term.trim();
    if !term.is_empty() {
        return term.to_string();
    }
    QUICK_PICKS.iter().find(|(_, s)| *s == sort).map_or_else(
        || format!("Everything by {}", sort_name(sort).to_lowercase()),
        |(label, _)| (*label).to_string(),
    )
}

/// The page size in use: a saved size the picker offers, otherwise the first it offers.
pub fn page_size(saved: u32) -> u32 {
    if crate::config::MOD_PAGE_SIZES.contains(&saved) {
        saved
    } else {
        crate::config::MOD_PAGE_SIZES[0]
    }
}

/// The facts the details window lists for a mod, from what the search already returned.
pub fn detail_lines(found: &ModInfo) -> Vec<(&'static str, String)> {
    let file = server_file(found).or_else(|| latest_file(found));
    let categories: Vec<&str> = found.categories.iter().map(|c| c.name.as_str()).collect();
    vec![
        (
            "Author",
            found.authors.first().map_or_else(|| "Unknown".to_string(), |a| a.name.clone()),
        ),
        ("Downloads", short_count(found.downloads)),
        ("Last updated", file.map_or_else(|| "unknown".to_string(), |f| short_date(&f.date))),
        ("File size", size_text(file.map_or(0, |f| f.size))),
        (
            "Categories",
            if categories.is_empty() {
                "None".to_string()
            } else {
                categories.join(", ")
            },
        ),
        ("Mod ID", found.id.to_string()),
    ]
}

/// Match the complete authority so userinfo, lookalikes and custom ports cannot
/// change the destination of a button labelled "Open on CurseForge".
pub(crate) fn curseforge_page(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (authority.eq_ignore_ascii_case("www.curseforge.com") || authority.eq_ignore_ascii_case("curseforge.com"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\')
}

/// A mod's CurseForge page: the link CurseForge gave, or the address that finds it by ID.
pub fn page_link(id: u64, website: Option<&str>) -> String {
    website
        .filter(|url| curseforge_page(url))
        .map_or_else(|| format!("https://www.curseforge.com/projects/{id}"), str::to_string)
}

/// Most pages opened by one click, and the count above which the click asks first.
pub const MAX_PAGES: usize = 20;
pub const ASK_ABOVE_PAGES: usize = 5;
const PAGE_PAUSE: Duration = Duration::from_millis(500);

/// The pages one click opens: only secure links without control or whitespace characters, and no more than `MAX_PAGES`.
pub fn pages_to_open(links: &[String]) -> Vec<String> {
    links.iter().filter(|url| curseforge_page(url)).take(MAX_PAGES).cloned().collect()
}

/// Opens each page in the browser from a background thread, `PAGE_PAUSE` apart so the browser keeps up.
pub fn open_pages(links: Vec<String>) {
    let links = pages_to_open(&links);
    if links.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for (position, url) in links.iter().enumerate() {
            if position > 0 {
                std::thread::sleep(PAGE_PAUSE);
            }
            #[cfg(windows)]
            let _ = crate::process::explorer().and_then(|mut command| command.arg(url).spawn());
            #[cfg(not(windows))]
            let _ = std::process::Command::new("xdg-open").arg(url).spawn();
        }
    });
}

/// Largest collection file that is read, in bytes.
const MAX_COLLECTION_FILE: u64 = 4 * 1024 * 1024;

/// Longest collection name.
pub const MAX_COLLECTION_NAME: usize = 60;

/// A collection name that is safe as a file name, trimmed, or why it isn't.
pub fn collection_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Type a name for the collection.");
    }
    if name.chars().count() > MAX_COLLECTION_NAME {
        return Err("Use at most 60 letters for the name.");
    }
    if name.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)) {
        return Err("A name can't hold slashes, colons, quotes, question marks, stars, bars or angle brackets.");
    }
    if name.ends_with('.') || name.starts_with('.') {
        return Err("A name can't start or end with a dot.");
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|port| {
        stem.strip_prefix(port)
            .is_some_and(|n| n.chars().count() == 1 && n.chars().all(|c| c.is_ascii_digit() || "\u{b9}\u{b2}\u{b3}".contains(c)))
    });
    let reserved = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) || numbered;
    if reserved {
        return Err("Windows doesn't allow that name.");
    }
    Ok(name.to_string())
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, Deserialize)]
pub struct CollectionMod {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    /// Store the launch flags so restoring a collection also restores its behavior.
    #[serde(default)]
    pub passive: bool,
    #[serde(default)]
    pub dev: bool,
}

/// A saved set of mods, kept as one JSON file in the Collections folder.
#[derive(Clone, Debug, PartialEq, serde::Serialize, Deserialize)]
pub struct Collection {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub mods: Vec<CollectionMod>,
    /// The file's name without `.json`, which is what deleting goes by.
    #[serde(skip)]
    pub file: String,
}

pub fn collections_dir() -> PathBuf {
    crate::config::data_dir().join("Collections")
}

/// True when a collection is already saved under `name`, which saving would replace. Windows file names ignore case.
pub fn collection_exists(dir: &std::path::Path, name: &str) -> bool {
    collection_name(name).is_ok_and(|name| dir.join(format!("{name}.json")).exists())
}

/// Writes a collection as `<dir>/<name>.json`, replacing one saved under the same name.
pub fn save_collection(dir: &std::path::Path, name: &str, mods: Vec<CollectionMod>) -> Result<(), String> {
    let name = collection_name(name)?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let collection = Collection {
        name: name.clone(),
        created: chrono::Local::now().to_rfc3339(),
        mods,
        file: String::new(),
    };
    let text = serde_json::to_vec_pretty(&collection).map_err(|e| e.to_string())?;
    crate::config::atomic_write(&dir.join(format!("{name}.json")), &text).map_err(|e| e.to_string())
}

/// Every collection in the folder, by name. Files that aren't collections are left alone.
pub fn load_collections(dir: &std::path::Path) -> Vec<Collection> {
    let mut found: Vec<Collection> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("json")))
        .filter_map(|e| {
            // A collection is a few lines per mod, so a big file is something else.
            if e.metadata().ok()?.len() > MAX_COLLECTION_FILE {
                return None;
            }
            let text = fs::read_to_string(e.path()).ok()?;
            let mut collection: Collection = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
            collection.file = e.path().file_stem()?.to_string_lossy().into_owned();
            // A hand-written file without a name is listed under its file name.
            if collection.name.trim().is_empty() {
                collection.name.clone_from(&collection.file);
            }
            Some(collection)
        })
        .collect();
    found.sort_by_key(|c| c.name.to_lowercase());
    found
}

/// Deletes the collection kept in `file` (a name from `load_collections`), never anything outside the folder.
pub fn delete_collection(dir: &std::path::Path, file: &str) -> Result<(), String> {
    if file.is_empty() || file.contains(['/', '\\', ':']) || file.starts_with('.') {
        return Err("That isn't a collection.".to_string());
    }
    fs::remove_file(dir.join(format!("{file}.json"))).map_err(|e| e.to_string())
}

/// The mods of `collection` that `have` doesn't hold yet, in the collection's order.
pub fn missing_from(collection: &Collection, have: &[u64]) -> Vec<CollectionMod> {
    let have: std::collections::HashSet<u64> = have.iter().copied().collect();
    let mut seen = std::collections::HashSet::new();
    collection
        .mods
        .iter()
        .filter(|m| m.id > 0 && !have.contains(&m.id) && seen.insert(m.id))
        .cloned()
        .collect()
}

/// One mod in the Markdown list.
pub struct MarkdownMod {
    pub id: u64,
    pub name: String,
    pub summary: String,
    pub link: String,
}

/// Free text as one Markdown line: whitespace folded, and the characters Markdown acts on escaped, so a
/// mod's name can't start a heading, a link or a list.
fn markdown_text(text: &str) -> String {
    let mut out = String::new();
    for (at, c) in text.split_whitespace().collect::<Vec<_>>().join(" ").chars().enumerate() {
        if "\\`*_[]<>#|~&".contains(c) || (at == 0 && "-+=".contains(c)) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A link target with the characters that would end or break `(url)` encoded.
fn markdown_url(url: &str) -> String {
    url.trim()
        .chars()
        .map(|c| match c {
            ' ' => "%20".to_string(),
            '(' => "%28".to_string(),
            ')' => "%29".to_string(),
            '<' => "%3C".to_string(),
            '>' => "%3E".to_string(),
            c if c.is_whitespace() => String::new(),
            c => c.to_string(),
        })
        .collect()
}

/// Export a dated Markdown summary with one section per mod.
pub fn markdown_list(mods: &[MarkdownMod], made: chrono::DateTime<chrono::Local>) -> String {
    let mut text = format!(
        "# ARK: Survival Ascended Mod List\n\nGenerated on: {}\nTotal mods: {}\n\n",
        made.format("%Y-%m-%d %H:%M:%S"),
        mods.len()
    );
    for m in mods {
        let name = markdown_text(&m.name);
        text.push_str(&format!("## {name}\n**Mod ID:** {}\n", m.id));
        let summary = markdown_text(&m.summary);
        if !summary.is_empty() {
            text.push_str(&format!("**Description:** {summary}\n"));
        }
        let link = markdown_url(&m.link);
        if !link.is_empty() {
            text.push_str(&format!("**Link:** [{name}]({link})\n"));
        }
        text.push('\n');
    }
    text
}

/// The file name the save box starts with, from the time given.
pub fn markdown_file_name(now: chrono::DateTime<chrono::Local>) -> String {
    format!("ModList_{}.md", now.format("%Y%m%d_%H%M%S"))
}

/// A mod file can be large, and a slow link is still a working one, so this is far longer than a lookup.
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(15 * 60);
/// The slowest link a whole file is waited for on, 2 Mbit/s, and the longest any file is.
const SLOW_LINK: u64 = 250_000;
const LONGEST_DOWNLOAD: Duration = Duration::from_secs(4 * 60 * 60);

/// How long a file of `size` bytes gets to arrive. 0 is a size CurseForge didn't give.
fn download_limit(size: u64) -> Duration {
    (DOWNLOAD_LIMIT + Duration::from_secs(size / SLOW_LINK)).min(LONGEST_DOWNLOAD)
}

const MAX_MOD_FILE: u64 = 4 * 1024 * 1024 * 1024;

/// How a save-to-folder run is going. The window reads it while a background thread fills it in.
#[derive(Default)]
pub struct DownloadJob {
    pub total: std::sync::atomic::AtomicUsize,
    pub done: std::sync::atomic::AtomicUsize,
    pub cancel: std::sync::atomic::AtomicBool,
    pub current: std::sync::Mutex<String>,
    pub outcome: std::sync::Mutex<Option<DownloadOutcome>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DownloadOutcome {
    pub saved: usize,
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
    /// Set when the run couldn't start at all, such as CurseForge not answering.
    pub error: Option<String>,
}

/// A file name that is safe to create inside the chosen folder: no folders, no characters Windows refuses.
pub fn download_name(id: u64, file_id: u64, name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let clean = if clean.is_empty() {
        format!("{file_id}.zip")
    } else {
        clean.to_string()
    };
    format!("{id}_{clean}")
}

struct Planned {
    label: String,
    file: String,
    url: String,
    /// What CurseForge lists for the file; a download that differs is not saved.
    listed: Listed,
}

/// The length and checksums CurseForge lists for a file: 0 and `None` where it lists nothing.
#[derive(Clone, Debug, Default, PartialEq)]
struct Listed {
    size: u64,
    sha1: Option<String>,
    md5: Option<String>,
}

impl Listed {
    fn of(file: &ModFile) -> Self {
        Self {
            size: file.size,
            sha1: file.hash(1),
            md5: file.hash(2),
        }
    }
}

/// Checksums of a download, worked out while it is written, for those CurseForge lists.
struct Digests {
    sha1: Option<ring::digest::Context>,
    md5: Option<Md5>,
}

impl Digests {
    fn new(listed: &Listed) -> Self {
        Self {
            sha1: listed
                .sha1
                .as_ref()
                .map(|_| ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY)),
            md5: listed.md5.as_ref().map(|_| Md5::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        if let Some(sha1) = self.sha1.as_mut() {
            sha1.update(bytes);
        }
        if let Some(md5) = self.md5.as_mut() {
            md5.update(bytes);
        }
    }

    /// Whether every checksum that was listed matches.
    fn matches(self, listed: &Listed) -> bool {
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let sha1 = self
            .sha1
            .zip(listed.sha1.as_ref())
            .is_none_or(|(context, want)| hex(context.finish().as_ref()) == *want);
        let md5 = self
            .md5
            .zip(listed.md5.as_ref())
            .is_none_or(|(context, want)| hex(&context.finish()) == *want);
        sha1 && md5
    }
}

/// MD5, for the files CurseForge lists only that checksum for. It guards against a wrong or damaged
/// download, not against an attacker, and the crate set has no MD5.
struct Md5 {
    state: [u32; 4],
    pending: Vec<u8>,
    length: u64,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            pending: Vec::with_capacity(64),
            length: 0,
        }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        self.length += bytes.len() as u64;
        if !self.pending.is_empty() {
            let take = (64 - self.pending.len()).min(bytes.len());
            self.pending.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.pending.len() == 64 {
                let block = std::mem::take(&mut self.pending);
                self.block(&block);
            }
        }
        let mut blocks = bytes.chunks_exact(64);
        for block in &mut blocks {
            self.block(block);
        }
        self.pending.extend_from_slice(blocks.remainder());
    }

    fn block(&mut self, block: &[u8]) {
        const SHIFTS: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
        static SINES: std::sync::OnceLock<[u32; 64]> = std::sync::OnceLock::new();
        let sines = SINES.get_or_init(|| std::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32));
        let words: Vec<u32> = block
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let sum = f.wrapping_add(a).wrapping_add(sines[i]).wrapping_add(words[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(sum.rotate_left(SHIFTS[i / 16 * 4 + i % 4]));
        }
        for (state, add) in self.state.iter_mut().zip([a, b, c, d]) {
            *state = state.wrapping_add(add);
        }
    }

    fn finish(mut self) -> [u8; 16] {
        let bits = self.length.wrapping_mul(8);
        let padding = if self.pending.len() < 56 {
            56 - self.pending.len()
        } else {
            120 - self.pending.len()
        };
        let mut tail = vec![0u8; padding];
        tail[0] = 0x80;
        tail.extend_from_slice(&bits.to_le_bytes());
        let length = self.length;
        self.update(&tail);
        self.length = length;
        let mut out = [0u8; 16];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

#[derive(Deserialize)]
struct UrlReply {
    data: Option<String>,
}

fn file_url(key: &str, id: u64, file: &ModFile) -> Result<String, String> {
    if let Some(url) = file.download_url.as_ref().filter(|url| !url.is_empty()) {
        return Ok(url.clone());
    }
    let (api, key) = connection(key)?;
    let reply = download_url_reply(crate::net::http(), api, key, id, file.id)?;
    reply
        .data
        .filter(|url| !url.is_empty())
        .ok_or_else(|| "The author doesn't allow downloads outside CurseForge.".to_string())
}

/// Asks CurseForge for a file's download link. The request carries the connection key, so it never follows
/// a redirect: the key must not travel to whatever server a redirect names.
fn download_url_reply(client: &ureq::Agent, api: &str, key: &str, id: u64, file_id: u64) -> Result<UrlReply, String> {
    let request = keyed(client.get(format!("{api}/mods/{id}/files/{file_id}/download-url")), key);
    request.call().map_err(api_error)?.body_mut().read_json().map_err(|e| e.to_string())
}

/// Copies the body to `file` in pieces, so a cancel is noticed within a moment instead of after the whole file.
fn copy_body(
    reader: &mut impl std::io::Read,
    file: &mut fs::File,
    digests: &mut Digests,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<u64, String> {
    use std::io::Write;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Cancelled.".into());
        }
        let read = reader.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            return Ok(copied);
        }
        file.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
        digests.update(&buffer[..read]);
        copied += read as u64;
    }
}

/// Moves the finished `part` over `path` only when it is the file that was asked for: the whole of what the
/// response promised, and the length and checksums CurseForge lists for it, and not cancelled meanwhile.
/// Otherwise `path` stays as it was.
fn publish_download(
    part: &std::path::Path,
    path: &std::path::Path,
    copied: u64,
    promised: Option<u64>,
    listed: &Listed,
    digests: Digests,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    if promised.is_some_and(|promised| promised != copied) {
        return Err("The download stopped before the whole file arrived.".to_string());
    }
    if listed.size != 0 && listed.size != copied {
        return Err("The download isn't the file CurseForge lists (its size differs), so it wasn't saved.".to_string());
    }
    if !digests.matches(listed) {
        return Err("The download isn't the file CurseForge lists (its checksum differs), so it wasn't saved.".to_string());
    }
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Cancelled.".into());
    }
    fs::rename(part, path).map_err(|e| e.to_string())
}

/// A temporary name of this download's own, so two downloads to one destination never write the same file:
/// what is verified is what is renamed into place.
fn part_path(path: &std::path::Path) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut part = path.as_os_str().to_owned();
    part.push(format!(
        ".{}-{}.part",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::path::PathBuf::from(part)
}

fn fetch_to(item: &Planned, path: &std::path::Path, cancel: &std::sync::atomic::AtomicBool) -> Result<(), String> {
    let url = item.url.as_str();
    if !url.starts_with("https://") {
        return Err("The download link isn't secure.".into());
    }
    // No key goes with this request: the link comes from CurseForge's file data, not from the API call that carries the key.
    if item.listed.sha1.is_none() && item.listed.md5.is_none() {
        return Err("CurseForge didn't provide a checksum for this file.".into());
    }
    let mut body = crate::net::asset_get(url, mod_asset_host, download_limit(item.listed.size))?.into_body();
    let expected = body.content_length();
    let part = part_path(path);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .map_err(|e| e.to_string())?;
        let mut reader = body.with_config().limit(MAX_MOD_FILE).reader();
        let mut digests = Digests::new(&item.listed);
        let copied = copy_body(&mut reader, &mut file, &mut digests, cancel)?;
        drop(file);
        publish_download(&part, path, copied, expected, &item.listed, digests, cancel)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Saves each planned file into `folder`, one at a time, stopping between files once cancelled.
fn save_plan(
    plan: Vec<Planned>,
    folder: &std::path::Path,
    job: &DownloadJob,
    fetch: impl Fn(&Planned, &std::path::Path) -> Result<(), String>,
) -> DownloadOutcome {
    use std::sync::atomic::Ordering::Relaxed;
    let mut outcome = DownloadOutcome::default();
    for item in plan {
        if job.cancel.load(Relaxed) {
            outcome.cancelled = true;
            break;
        }
        *crate::engine::lock(&job.current) = item.label.clone();
        match fetch(&item, &folder.join(&item.file)) {
            Ok(()) => outcome.saved += 1,
            Err(_) if job.cancel.load(Relaxed) => {
                outcome.cancelled = true;
                break;
            }
            Err(error) => outcome.failed.push((item.label, error)),
        }
        job.done.fetch_add(1, Relaxed);
    }
    outcome
}

/// The file to save for sharing or offline use: the Windows server one, never a client package.
fn downloadable_file(info: &ModInfo) -> Result<&ModFile, String> {
    server_file(info).ok_or_else(|| "CurseForge lists no Windows server file for this mod, so there is nothing to save.".to_string())
}

/// Downloads the server files of `ids` from CurseForge into `folder`, for sharing or offline use.
/// It reports through `job` and finishes by filling in its outcome.
pub fn download_to_folder(key: &str, ids: &[u64], folder: &std::path::Path, job: &DownloadJob) {
    use std::sync::atomic::Ordering::Relaxed;
    let outcome = (|| {
        fs::create_dir_all(folder).map_err(|e| format!("That folder couldn't be used: {e}"))?;
        let mut ids = ids.to_vec();
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(*id));
        let found = by_id(key, &ids)?;
        let mut failed = Vec::new();
        let mut plan = Vec::new();
        for id in &ids {
            let Some(info) = found.iter().find(|f| f.id == *id) else {
                failed.push((format!("Mod {id}"), "CurseForge doesn't list this mod.".to_string()));
                continue;
            };
            let file = match downloadable_file(info) {
                Ok(file) => file,
                Err(error) => {
                    failed.push((info.name.clone(), error));
                    continue;
                }
            };
            if job.cancel.load(Relaxed) {
                break;
            }
            match file_url(key, *id, file) {
                Ok(url) => plan.push(Planned {
                    label: info.name.clone(),
                    file: download_name(*id, file.id, &file.name),
                    url,
                    listed: Listed::of(file),
                }),
                Err(error) => failed.push((info.name.clone(), error)),
            }
        }
        job.total.store(plan.len() + failed.len(), Relaxed);
        job.done.store(failed.len(), Relaxed);
        let mut outcome = save_plan(plan, folder, job, |item, path| fetch_to(item, path, &job.cancel));
        outcome.failed.splice(0..0, failed);
        outcome.cancelled |= job.cancel.load(Relaxed);
        Ok::<_, String>(outcome)
    })();
    *crate::engine::lock(&job.outcome) = Some(outcome.unwrap_or_else(|error| DownloadOutcome {
        error: Some(error),
        ..DownloadOutcome::default()
    }));
}

#[cfg(test)]
mod bulk_tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    fn server() -> Server {
        Server {
            mods: vec![1, 2, 3, 4],
            disabled_mods: vec![2],
            passive_mods: vec![3],
            dev_mods: vec![4],
            ..Server::default()
        }
    }

    #[test]
    fn a_bulk_change_to_every_mod_of_a_long_list_is_not_quadratic() {
        let ids: Vec<u64> = (1..=60_000).collect();
        let mut s = Server {
            mods: ids.clone(),
            disabled_mods: ids.iter().copied().step_by(2).collect(),
            passive_mods: ids.iter().copied().step_by(3).collect(),
            ..Server::default()
        };
        let started = std::time::Instant::now();
        assert_eq!(apply_bulk(&mut s, &ids, Bulk::Off), 60_000);
        assert_eq!(s.disabled_mods.len(), 60_000, "no mod is listed twice");
        assert_eq!(apply_bulk(&mut s, &ids, Bulk::Remove), 60_000);
        assert!(s.mods.is_empty() && s.disabled_mods.is_empty() && s.passive_mods.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bulk_on_off_and_passive_keep_the_list_tidy() {
        let mut s = server();
        assert_eq!(
            apply_bulk(&mut s, &[1, 2, 9], Bulk::On),
            2,
            "mods that aren't on the server don't count"
        );
        assert!(s.disabled_mods.is_empty());
        apply_bulk(&mut s, &[1, 4], Bulk::Off);
        apply_bulk(&mut s, &[1], Bulk::Off);
        assert_eq!(s.disabled_mods, vec![1, 4], "turning off twice adds nothing");
        apply_bulk(&mut s, &[1, 3], Bulk::Passive);
        assert_eq!(s.passive_mods, vec![3, 1]);
        apply_bulk(&mut s, &[3], Bulk::Normal);
        assert_eq!(s.passive_mods, vec![1]);
        assert_eq!(s.mods, vec![1, 2, 3, 4], "order is untouched");
    }

    #[test]
    fn bulk_remove_drops_every_record() {
        let mut s = server();
        assert_eq!(apply_bulk(&mut s, &[2, 3, 4], Bulk::Remove), 3);
        assert_eq!(s.mods, vec![1]);
        assert!(s.disabled_mods.is_empty() && s.passive_mods.is_empty() && s.dev_mods.is_empty());
    }

    #[test]
    fn invert_only_flips_what_is_shown() {
        let picked: std::collections::HashSet<u64> = [1, 9].into_iter().collect();
        let flipped = inverted(&[1, 2, 3], &picked);
        assert_eq!(flipped, [2, 3].into_iter().collect());
        assert!(inverted(&[], &picked).is_empty());
    }

    #[test]
    fn download_names_stay_inside_the_folder() {
        assert_eq!(download_name(5, 7, "Mod-1.0.zip"), "5_Mod-1.0.zip");
        assert_eq!(download_name(5, 7, "..\\..\\evil.zip"), "5_evil.zip");
        assert_eq!(download_name(5, 7, "a:b?.zip"), "5_a_b_.zip");
        assert_eq!(download_name(5, 7, "  "), "5_7.zip");
        assert_eq!(download_name(5, 7, ". ."), "5_7.zip", "dots and spaces alone leave no name");
        assert_eq!(download_name(5, 7, "dir/../ x.zip. "), "5_x.zip");
    }

    fn planned(names: &[&str]) -> Vec<Planned> {
        names
            .iter()
            .map(|n| Planned {
                label: n.to_string(),
                file: format!("{n}.zip"),
                url: format!("https://x/{n}"),
                listed: Listed::default(),
            })
            .collect()
    }

    #[test]
    fn a_download_run_counts_saves_and_failures() {
        let job = DownloadJob::default();
        let out = save_plan(planned(&["a", "b", "c"]), std::path::Path::new("out"), &job, |item, _| {
            if item.url.ends_with('b') {
                Err("no".into())
            } else {
                Ok(())
            }
        });
        assert_eq!((out.saved, out.failed.len(), out.cancelled), (2, 1, false));
        assert_eq!(job.done.load(Relaxed), 3);
    }

    #[test]
    fn a_file_stopped_by_cancel_is_not_a_failure() {
        let job = DownloadJob::default();
        let out = save_plan(planned(&["a", "b"]), std::path::Path::new("out"), &job, |_, _| {
            job.cancel.store(true, Relaxed);
            Err("Cancelled.".into())
        });
        assert_eq!((out.saved, out.failed.len(), out.cancelled), (0, 0, true));
    }

    #[test]
    fn copying_stops_as_soon_as_cancel_is_set() {
        let path = std::env::temp_dir().join(format!("ash-w3-copy-{}.bin", std::process::id()));
        let mut file = fs::File::create(&path).unwrap();
        let data = vec![7u8; 200_000];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut digests = Digests::new(&Listed::default());
        assert_eq!(copy_body(&mut &data[..], &mut file, &mut digests, &cancel), Ok(200_000));
        cancel.store(true, Relaxed);
        assert!(copy_body(&mut &data[..], &mut file, &mut digests, &cancel).is_err());
        drop(file);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn cancelling_stops_before_the_next_file() {
        let job = DownloadJob::default();
        let out = save_plan(planned(&["a", "b", "c"]), std::path::Path::new("out"), &job, |_, _| {
            job.cancel.store(true, Relaxed);
            Ok(())
        });
        assert_eq!(out.saved, 1);
        assert!(out.cancelled);
    }

    #[test]
    fn download_url_lookup_does_not_follow_a_redirect_with_the_key() {
        use std::io::{Read, Write};
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let first_port = first.local_addr().unwrap().port();
        let target = format!("http://127.0.0.1:{}/elsewhere", other.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = first.accept().unwrap();
            let mut seen = [0u8; 2048];
            let _ = stream.read(&mut seen);
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        });
        let reply = download_url_reply(
            &ureq::Agent::new_with_defaults(),
            &format!("http://127.0.0.1:{first_port}"),
            "secret-key",
            1,
            2,
        );
        server.join().unwrap();
        assert!(reply.is_err(), "a redirect answer is not a link");
        assert!(
            matches!(other.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "nothing contacted the redirect target"
        );
    }

    fn temp_pair(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ash-t8-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        (dir.join("mod.zip.part"), dir.join("mod.zip"))
    }

    /// Publishes `bytes` as `part`, checksummed the way a download is.
    fn publish(
        part: &std::path::Path,
        dest: &std::path::Path,
        bytes: &[u8],
        promised: Option<u64>,
        listed: &Listed,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        fs::write(part, bytes).unwrap();
        let mut digests = Digests::new(listed);
        digests.update(bytes);
        publish_download(part, dest, bytes.len() as u64, promised, listed, digests, cancel)
    }

    #[test]
    fn a_short_or_wrong_download_keeps_the_good_copy() {
        let (part, dest) = temp_pair("size");
        let no_cancel = std::sync::atomic::AtomicBool::new(false);
        fs::write(&dest, b"previous good copy").unwrap();
        let wrong = Listed {
            size: 5_000,
            ..Listed::default()
        };
        let err = publish(&part, &dest, b"short error page", Some(16), &wrong, &no_cancel).unwrap_err();
        assert!(err.contains("size differs"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"previous good copy");
        publish(
            &part,
            &dest,
            b"short error page",
            Some(16),
            &Listed {
                size: 16,
                ..Listed::default()
            },
            &no_cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"short error page", "the listed length is accepted");
        let _ = fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn the_listed_checksum_is_checked_before_replacing() {
        let (part, dest) = temp_pair("hash");
        let no_cancel = std::sync::atomic::AtomicBool::new(false);
        fs::write(&dest, b"old").unwrap();
        let right = "a9993e364706816aba3e25717850c26c9cd0d89d";
        let wrong = Listed {
            size: 3,
            sha1: Some("0".repeat(40)),
            md5: None,
        };
        assert!(publish(&part, &dest, b"abc", None, &wrong, &no_cancel).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        publish(
            &part,
            &dest,
            b"abc",
            None,
            &Listed {
                size: 3,
                sha1: Some(right.into()),
                md5: None,
            },
            &no_cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
        let file: ModFile = serde_json::from_str(&format!(
            r#"{{"id":1,"fileName":"a.zip","fileLength":3,"hashes":[{{"value":"AB","algo":2}},{{"value":"{}","algo":1}}]}}"#,
            right.to_uppercase()
        ))
        .unwrap();
        assert_eq!(
            Listed::of(&file),
            Listed {
                size: 3,
                sha1: Some(right.into()),
                md5: Some("ab".into())
            },
            "both lists are kept, lowercase"
        );
        let _ = fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn each_download_to_one_destination_has_its_own_part_file() {
        let dest = std::path::Path::new("mods").join("1_a.zip");
        let (first, second) = (part_path(&dest), part_path(&dest));
        assert_ne!(first, second, "two downloads must not share a part file");
        for part in [&first, &second] {
            assert!(part.starts_with("mods") && part.to_string_lossy().ends_with(".part") && part != &dest);
        }
    }

    #[test]
    fn a_file_listed_only_by_md5_is_still_checked() {
        let (part, dest) = temp_pair("md5");
        let no_cancel = std::sync::atomic::AtomicBool::new(false);
        fs::write(&dest, b"old").unwrap();
        let only_md5 = |md5: &str| Listed {
            size: 0,
            sha1: None,
            md5: Some(md5.into()),
        };
        assert!(publish(&part, &dest, b"abc", None, &only_md5(&"0".repeat(32)), &no_cancel).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        publish(
            &part,
            &dest,
            b"abc",
            None,
            &only_md5("900150983cd24fb0d6963f7d28e17f72"),
            &no_cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
        let _ = fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn md5_matches_the_standard_vectors_however_the_input_is_cut() {
        let hex = |bytes: &[u8], cut: usize| {
            let mut md5 = Md5::new();
            bytes.chunks(cut).for_each(|piece| md5.update(piece));
            md5.finish().iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        assert_eq!(hex(b"", 1), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(b"abc", 1), "900150983cd24fb0d6963f7d28e17f72");
        let fox = b"The quick brown fox jumps over the lazy dog";
        for cut in [1, 5, 64, 100] {
            assert_eq!(hex(fox, cut), "9e107d9d372bb6826bd81d3542a419d6", "cut {cut}");
        }
        // 56 and 64 bytes are where the padding changes shape.
        assert_eq!(hex(&[b'a'; 56], 7), "3b0c8ac703f828b04c6c197006d17218");
        assert_eq!(hex(&[b'a'; 64], 64), "014842d480b571495a4a0363793f7367");
    }

    #[test]
    fn a_download_cancelled_while_checked_is_not_published() {
        let (part, dest) = temp_pair("cancel");
        fs::write(&dest, b"old").unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let err = publish(&part, &dest, b"abc", None, &Listed::default(), &cancelled).unwrap_err();
        assert_eq!(err, "Cancelled.");
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        let _ = fs::remove_dir_all(dest.parent().unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_the_folder_once_and_stop_when_told() {
        let dir = std::env::temp_dir().join(format!("asa-sizes-{}", std::process::id()));
        let server = Server {
            folder: dir.to_string_lossy().into_owned(),
            mods: vec![11, 22],
            ..Server::default()
        };
        for (id, bytes) in [(11u64, 5usize), (22, 7), (33, 9)] {
            let folder = server.mods_dir().join(format!("{id}_x"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("a.pak"), vec![0; bytes]).unwrap();
        }
        let sizes = installed_sizes(&server, || false);
        assert_eq!(
            (sizes.get(&11), sizes.get(&22), sizes.get(&33)),
            (Some(&5), Some(&7), None),
            "only the server's own mods"
        );
        assert!(
            installed_sizes(&server, || true).is_empty(),
            "nothing more once it's no longer wanted"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn changing_api_keys_discards_cached_successes_and_errors() {
        let mut cache = ConnectionCache::default();
        let old = cache.for_key("first");
        old.failed = Some((Instant::now(), "rejected".into()));
        old.found.push((42, Instant::now(), None));
        assert!(cache.for_key(" first ").failed.is_some());
        let new = cache.for_key("second");
        assert!(new.failed.is_none() && new.found.is_empty());
    }

    #[test]
    fn blank_keys_select_asa_and_personal_keys_use_only_the_general_api() {
        for blank in ["", "  \n"] {
            assert_eq!(select_connection(blank, " client\r\n").unwrap(), (ASA_API, "client"));
            assert!(select_connection(blank, " ").is_err());
            assert_eq!(has_connection(blank), connection(blank).is_ok());
        }
        for client in ["", "client"] {
            assert_eq!(select_connection("  custom-key \n", client).unwrap(), (API, "custom-key"));
        }
        assert!(lookup("", &[]).unwrap().found.is_empty());
    }

    #[test]
    fn pagination_stays_inside_the_api_limits() {
        assert_eq!(page_bounds(&Query::default()), (1, 0));
        assert_eq!(
            page_bounds(&Query {
                page: 2,
                per_page: 100,
                ..Query::default()
            }),
            (50, 100)
        );
        assert_eq!(
            page_bounds(&Query {
                page: u32::MAX,
                per_page: 50,
                ..Query::default()
            }),
            (50, 9950)
        );
        assert_eq!(
            page_bounds(&Query {
                page: 832,
                per_page: 12,
                ..Query::default()
            }),
            (12, 9984)
        );
        assert_eq!(
            page_bounds(&Query {
                page: 833,
                per_page: 12,
                ..Query::default()
            }),
            (4, 9996)
        );
    }

    #[test]
    #[ignore = "read-only live CurseForge requests"]
    fn the_configured_connection_searches_filters_pages_and_checks_server_files() {
        let key = std::env::var("CURSEFORGE_API_KEY").unwrap_or_default();
        let category_list = categories(&key).unwrap();
        assert!(!category_list.is_empty());
        let query = Query {
            term: "structures".into(),
            sort: 2,
            per_page: 2,
            ..Query::default()
        };
        let first = search(&key, &query).unwrap();
        let next = search(&key, &Query { page: 1, ..query.clone() }).unwrap();
        assert_eq!(first.pagination.index, 0);
        assert_eq!(next.pagination.index, 2);
        assert!(!first.mods.is_empty() && !next.mods.is_empty());
        assert_ne!(first.mods[0].id, next.mods[0].id);
        let filtered = search(
            &key,
            &Query {
                categories: vec![category_list[0].id],
                per_page: 2,
                sort: 2,
                ..Query::default()
            },
        )
        .unwrap();
        assert!(filtered
            .mods
            .iter()
            .all(|m| m.categories.iter().any(|c| c.id == category_list[0].id)));
        let found = by_id(&key, &[1005639, 999_999_999]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 1005639);
        let latest = server_file(&found[0]).expect("Windows server file");
        let requirements = file_relations(&key, &[latest.id, latest.id]).unwrap();
        assert!(
            requirements.contains_key(&latest.id),
            "No dependency metadata for the requested file"
        );
        assert_eq!(
            freshness(
                Some(&Downloaded {
                    file: latest.id,
                    date: latest.date.clone()
                }),
                true,
                Some(&found[0])
            ),
            Freshness::UpToDate
        );
        assert_eq!(
            freshness(
                Some(&Downloaded {
                    file: 1,
                    date: String::new()
                }),
                true,
                Some(&found[0])
            ),
            Freshness::UpdateReady
        );
        assert!(categories("invalid-key").unwrap_err().contains("rejected"));
    }

    #[test]
    fn a_search_reply_knows_its_place_and_its_facts() {
        let text = r#"{"data":[{"id":7,"name":"A","dateCreated":"2024-03-02T12:00:00Z","categories":[{"id":5,"name":"Maps"}],
            "latestFiles":[{"fileLength":10,"fileDate":"2025-01-02T12:00:00Z","gameVersions":["1.0"]}]}],
            "pagination":{"index":10,"pageSize":10,"resultCount":10,"totalCount":25}}"#;
        let reply: Reply<ModInfo> = serde_json::from_str(text).unwrap();
        assert_eq!(reply.pagination.last(), 20);
        assert!(reply.pagination.has_more());
        assert!(!Pagination {
            index: 20,
            shown: 5,
            total: 25
        }
        .has_more());
        assert!(!Pagination {
            index: 9990,
            shown: 10,
            total: 20_000
        }
        .has_more());
        assert_eq!(
            Pagination {
                index: u32::MAX,
                shown: 10,
                total: 5
            }
            .last(),
            u32::MAX,
            "a wild reply can't overflow"
        );
        let line = details(&reply.data[0]);
        assert!(
            line.contains("Mod ID 7") && line.contains("Maps") && line.contains("2025") && line.contains("2024") && line.contains("1.0"),
            "{line}"
        );
    }

    #[test]
    fn a_null_in_one_mod_does_not_fail_the_whole_page() {
        let text = r#"{"data":[{"id":1,"name":null,"summary":null,"downloadCount":null,"latestFiles":null,"categories":null,
            "links":null,"logo":null,"dateCreated":null,"mainFileId":null,"authors":null,"isAvailable":null},
            {"id":2,"name":"B","latestFiles":[{"id":null,"fileName":null,"fileLength":null,"fileDate":null,"gameVersions":null}],
            "authors":[{"name":null}],"categories":[{"id":3,"name":null}],"logo":{"thumbnailUrl":null}}],
            "pagination":{"index":null,"resultCount":null,"totalCount":null}}"#;
        let reply: Reply<ModInfo> = serde_json::from_str(text).unwrap();
        assert_eq!(reply.data.len(), 2);
        let first = &reply.data[0];
        assert!(first.name.is_empty() && first.summary.is_empty() && first.files.is_empty() && first.authors.is_empty());
        assert!(first.available, "a null availability counts as listed");
        assert_eq!(reply.data[1].files[0].name, "");
        assert!(
            serde_json::from_str::<ModInfo>(r#"{"name":"No id"}"#).is_err(),
            "a mod still needs its id"
        );
    }

    #[test]
    fn a_mod_with_missing_facts_says_so() {
        let found: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A"}"#).unwrap();
        assert!(details(&found).contains("Updated unknown"));
    }

    #[test]
    fn the_games_library_says_which_file_a_server_has() {
        let text = "\u{feff}{\"installedMods\":[{\"details\":{\"iD\":12},\"installedFile\":{\"iD\":500,\"fileDate\":\"2025-01-02T12:00:00.000Z\"}},{\"details\":{\"iD\":34}},{\"nothing\":1}]}";
        let files = downloaded_files(text);
        assert_eq!(
            files[&12],
            Downloaded {
                file: 500,
                date: "2025-01-02T12:00:00.000Z".to_string()
            }
        );
        assert_eq!(files[&34], Downloaded::default());
        assert_eq!(files.len(), 2);
        assert!(downloaded_files("not json").is_empty());
        assert!(downloaded_files("{}").is_empty());
    }

    #[test]
    fn a_mod_is_compared_by_file_then_by_date() {
        let found: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A","mainFileId":600,"latestFiles":[{"id":600,"fileName":"a-windowsserver.zip","fileDate":"2025-06-01T00:00:00Z"}]}"#).unwrap();
        let have = |file, date: &str| Downloaded {
            file,
            date: date.to_string(),
        };
        let state = |have: &Downloaded| freshness(Some(have), true, Some(&found));
        assert_eq!(state(&have(500, "")), Freshness::UpdateReady);
        assert_eq!(state(&have(600, "")), Freshness::UpToDate);
        assert_eq!(state(&have(700, "")), Freshness::UpToDate, "a mod rolled back isn't an update");
        assert_eq!(state(&have(0, "2025-01-01T00:00:00Z")), Freshness::UpdateReady);
        assert_eq!(state(&have(0, "2025-07-01T00:00:00Z")), Freshness::UpToDate);
        assert_eq!(state(&have(0, "")), Freshness::Unknown);
        assert_eq!(
            state(&have(0, "2025-05-31.23.59.59")),
            Freshness::Unknown,
            "not a date either format knows"
        );
        assert_eq!(
            state(&have(0, "2025.05.31-23.59.59")),
            Freshness::UpdateReady,
            "the library's own date format"
        );
        assert_eq!(state(&have(0, "2025.06.01-00.00.01")), Freshness::UpToDate);
        let fractional: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A","mainFileId":600,"latestFiles":[{"id":600,"fileName":"a-windowsserver.zip","fileDate":"2026-02-07T04:45:18.693Z"}]}"#).unwrap();
        assert_eq!(
            freshness(Some(&have(0, "2026.02.07-04.45.18")), true, Some(&fractional)),
            Freshness::UpToDate,
            "the same second is the same file"
        );
        assert_eq!(freshness(None, false, Some(&found)), Freshness::NotDownloaded);
        assert_eq!(freshness(None, true, Some(&found)), Freshness::Unknown);
        assert_eq!(freshness(Some(&have(600, "")), true, None), Freshness::Gone);
        let hidden: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A","isAvailable":false}"#).unwrap();
        assert_eq!(freshness(Some(&have(600, "")), true, Some(&hidden)), Freshness::Gone);
    }

    #[test]
    fn a_checked_mod_has_its_facts_ready_to_show() {
        let found: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A","summary":"Adds things","downloadCount":1500,"authors":[{"name":"Sam"}],"mainFileId":600,
            "links":{"websiteUrl":"https://example.com/a"},"latestFiles":[{"id":600,"fileName":"a-windowsserver.zip","fileDate":"2025-06-15T12:00:00Z"}]}"#).unwrap();
        let have = Downloaded {
            file: 500,
            date: "2025-01-15T12:00:00Z".to_string(),
        };
        let checked = mod_check(Some(&have), true, Some(&found));
        assert_eq!(checked.freshness, Freshness::UpdateReady);
        assert_eq!(checked.name.as_deref(), Some("A"));
        assert!(
            checked.facts.starts_with("By Sam  |  Updated Jun")
                && checked.facts.contains("1.5k downloads")
                && checked.facts.contains("Your copy: Jan"),
            "{}",
            checked.facts
        );
        assert!(
            !checked.facts.contains("File size"),
            "a size CurseForge didn't give isn't shown as 0"
        );
        assert_eq!(checked.website, None);
        assert!(mod_check(None, false, None).facts.is_empty());
    }

    #[test]
    fn the_installed_copy_formats_the_native_game_date_like_the_same_rfc3339_instant() {
        let found: ModInfo = serde_json::from_str(r#"{"id":1,"name":"Date test"}"#).unwrap();
        let text = " 2026.11.04-23.19.52 ";
        let same = short_date("2026-11-04T23:19:52Z");
        assert_ne!(same, "unknown");
        assert_eq!(short_date(text), same);
        let have = Downloaded {
            file: 9,
            date: text.into(),
        };
        assert!(mod_check(Some(&have), true, Some(&found))
            .facts
            .contains(&format!("Your copy: {same}")));
    }

    #[test]
    fn library_records_of_deleted_folders_are_dropped() {
        let text = r#"{"other":1,"installedMods":[{"pathOnDisk":"83374/1_a"},{"pathOnDisk":"83374/2_b"},{"details":{}}]}"#;
        let tidied = library_without_missing(text, |folder| folder.ends_with("1_a")).unwrap();
        let library: serde_json::Value = serde_json::from_str(&tidied).unwrap();
        assert_eq!(
            library["installedMods"].as_array().unwrap().len(),
            2,
            "a record with no path is left alone"
        );
        assert_eq!(library["other"], 1);
        assert_eq!(library_without_missing(text, |_| true), None);
        assert_eq!(
            library_without_missing("half a fi", |_| false),
            None,
            "a file that can't be read is never rewritten"
        );
    }

    #[test]
    #[ignore = "requires a copy of the live Proton fixture's CurseForge files"]
    fn read_live_mod_library_with_the_hub() {
        let server = Server {
            folder: std::env::var("HUB_TEST_MOD_INSTALL").expect("mod fixture folder"),
            ..Server::default()
        };
        let disk = installed_files(&server).expect("read ASA's mod library and package directories");
        let files: std::collections::BTreeMap<_, _> = disk.into_iter().map(|(project, downloaded)| (project, downloaded.file)).collect();
        println!("HUB_INSTALLED_MODS {}", serde_json::to_string(&files).unwrap());
    }

    #[test]
    fn game_library_paths_use_either_separator_and_stay_in_the_mod_directory() {
        for path in ["83374/1_a", r"83374\1_a", r"83374/.\1_a/"] {
            assert_eq!(library_payload_folder(path), Some("1_a"));
        }
        for path in [
            r"83374\..\1_a",
            r"83374\1_a/../2_b",
            r"83374\1_a\x",
            r"C:\83374\1_a",
            r"\\host\83374\1_a",
            "/83374/1_a",
            "1234/1_a",
            "83374/1_a.",
        ] {
            assert_eq!(library_payload_folder(path), None, "{path}");
        }
        let text = r#"{"installedMods":[{"pathOnDisk":"83374\\..\\1_a"}]}"#;
        assert_eq!(library_without_missing(text, |_| panic!("unexpected folder lookup")), None);
    }

    #[test]
    fn resetting_mods_clears_the_library_and_leftovers() {
        let root = std::env::temp_dir().join(format!("hub-library-{}", std::process::id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1],
            ..Server::default()
        };
        let dir = server.mods_dir();
        fs::create_dir_all(dir.join("1_keep")).unwrap();
        fs::create_dir_all(dir.join(".temp")).unwrap();
        fs::create_dir_all(library_path(&server).parent().unwrap()).unwrap();
        fs::write(library_path(&server), r#"{"installedMods":[{"pathOnDisk":"83374/1_keep"}]}"#).unwrap();
        assert_eq!(reset_all(&server, &[]), Ok((1, 0)));
        assert!(!dir.join(".temp").exists());
        assert_eq!(fs::read_to_string(library_path(&server)).unwrap(), r#"{"installedMods":[]}"#);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_big_file_gets_the_time_a_slow_link_needs() {
        assert_eq!(download_limit(0), DOWNLOAD_LIMIT);
        // 2 GB at 15 Mbit/s takes about 18 minutes.
        assert!(download_limit(2_000_000_000) > Duration::from_secs(2_000_000_000 / 1_875_000));
        assert!(download_limit(MAX_MOD_FILE) <= LONGEST_DOWNLOAD);
    }

    #[cfg(windows)]
    #[test]
    fn a_mod_only_partly_deleted_is_not_kept_as_installed() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("hub-mod-locked-{}", crate::config::new_id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1, 2],
            auto_managed_mods: true,
            ..Server::default()
        };
        let dir = server.mods_dir();
        for name in ["1_locked", "2_free"] {
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(dir.join(name).join("a.pak"), "a").unwrap();
        }
        fs::create_dir_all(library_path(&server).parent().unwrap()).unwrap();
        fs::write(
            library_path(&server),
            r#"{"installedMods":[{"pathOnDisk":"83374/1_locked"},{"pathOnDisk":"83374/2_free"},{"pathOnDisk":"83374/9_other"}]}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.join("9_other")).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("1_locked").join("a.pak"))
            .unwrap();
        assert!(clean_before_start(&server, &[]).is_err());
        assert!(dir.join("1_locked").is_dir());
        assert_eq!(
            fs::read_to_string(library_path(&server)).unwrap(),
            r#"{"installedMods":[{"pathOnDisk":"83374/9_other"}]}"#,
            "so the game fetches it whole"
        );
        drop(held);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn redownloading_checks_the_effective_fetch_flag_and_keeps_unloaded_copies() {
        let root = std::env::temp_dir().join(format!("hub-mod-redownload-{}", crate::config::new_id()));
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1, 2],
            disabled_mods: vec![2],
            auto_managed_mods: true,
            extra_args: "-automanagedmods=false".into(),
            ..Server::default()
        };
        let folder = server.mods_dir();
        for name in ["1_enabled", "2_disabled", "3_passive", "4_unlisted"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        assert!(reset_all(&server, &[]).unwrap_err().contains("don't let it fetch"));
        assert_eq!(
            fs::read_dir(&folder).unwrap().count(),
            4,
            "nothing changed while effective fetching was off"
        );
        server.auto_managed_mods = false;
        server.extra_args = "-AutoManagedMods -PassiveMods=3".into();
        assert_eq!(
            reset_all(&server, &[1]),
            Ok((1, 0)),
            "the custom fetch flag works but the sibling's copy stays"
        );
        assert!(folder.join("1_enabled").is_dir() && folder.join("2_disabled").is_dir() && folder.join("4_unlisted").is_dir());
        assert!(!folder.join("3_passive").exists());
        server.extra_args.clear();
        assert_eq!(
            remove_all(&server, &[]),
            Ok((3, 0)),
            "only intentional removal can delete without fetching"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_link_in_the_mods_folder_path_is_never_followed_out_of_the_server() {
        let root = std::env::temp_dir().join(format!("hub-modlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let server = Server {
            folder: root.join("server").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let outside = root.join("shared");
        fs::create_dir_all(outside.join("5_other")).unwrap();
        fs::create_dir_all(outside.join(".temp")).unwrap();
        fs::create_dir_all(server.mods_dir().parent().unwrap()).unwrap();
        // A junction needs no special rights, unlike a symbolic link.
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(server.mods_dir())
            .arg(&outside)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stdout));
        assert!(reset_all(&server, &[]).is_err());
        assert!(clean_folder(&server, &[]).is_err());
        assert!(outside.join("5_other").is_dir() && outside.join(".temp").is_dir());
        fs::remove_dir(server.mods_dir()).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_library_led_out_of_the_server_is_never_changed_and_nothing_is_deleted() {
        let root = std::env::temp_dir().join(format!("hub-library-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Downloads its own mods, so a refusal can only come from the library check.
        let server = Server {
            folder: root.join("server").to_string_lossy().into_owned(),
            mods: vec![1],
            auto_managed_mods: true,
            ..Server::default()
        };
        fs::create_dir_all(server.mods_dir().join("1_keep")).unwrap();
        let other = root.join("other");
        fs::create_dir_all(other.join(GAME_ID.to_string())).unwrap();
        let records = r#"{"installedMods":[{"pathOnDisk":"83374/9_theirs"}]}"#;
        fs::write(other.join(GAME_ID.to_string()).join("library.json"), records).unwrap();
        // The library's folder leads into another install's.
        if !crate::paths::junction(&server.mods_data_dir(), &other) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        assert!(clean_before_start(&server, &[]).is_err());
        assert!(server.mods_dir().join("1_keep").is_dir(), "refused before anything changed");
        // A clean or reset checks both before deleting a single folder, and says so.
        assert!(reset_all(&server, &[]).unwrap_err().contains("library"));
        assert!(clean_folder(
            &Server {
                mods: Vec::new(),
                ..server.clone()
            },
            &[]
        )
        .is_err());
        assert!(server.mods_dir().join("1_keep").is_dir(), "refused before anything was deleted");
        assert_eq!(
            fs::read_to_string(other.join(GAME_ID.to_string()).join("library.json")).unwrap(),
            records,
            "neither tidied nor deleted"
        );
        fs::remove_dir(server.mods_data_dir()).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Cut down from a real reply, where the main file is the Xbox one.
    const PUBLIC_REPLY: &str = r#"{"id":1005639,"title":"Club ARK","summary":"A place to meet","game":"ark-survival-ascended","categories":["Maps"],"links":[],
        "urls":{"curseforge":"https://www.curseforge.com/ark-survival-ascended/mods/club-ark"},"downloads":{"monthly":0,"total":2625235},
        "members":[{"title":"Owner","username":"Sam","id":1}],
        "files":[{"id":7587683,"name":"club ark-xboxxs 222.zip","filesize":2077000777,"uploaded_at":"2026-02-07T04:46:11.667Z","versions":["1.0"]},
            {"id":7587681,"name":"club ark-windowsserver 222.zip","filesize":103496836,"uploaded_at":"2026-02-07T04:45:18.693Z","versions":["1.0"]},
            {"id":7140030,"name":"club ark-windowsserver 221.zip","filesize":5,"uploaded_at":"2025-10-23T06:09:13.447Z","versions":["1.0"]}],
        "download":{"id":7587683,"name":"club ark-xboxxs 222.zip"},
        "thumbnail":"https://83374.media.forgecdn.net/avatars/thumbnails/1016/95/256/256/638541858414505962.png"}"#;

    fn public_sample() -> ModInfo {
        serde_json::from_str::<PublicMod>(PUBLIC_REPLY).unwrap().into()
    }

    #[test]
    fn only_a_known_older_file_id_is_a_mod_update() {
        let mut found = public_sample();
        assert_eq!(
            mod_update(
                1005639,
                Some(&Downloaded {
                    file: 1,
                    date: String::new()
                }),
                Some(&found)
            ),
            None,
            "no release type known, so no update"
        );
        found.files.iter_mut().for_each(|file| file.release_type = 1);
        let latest = server_file(&found).unwrap().id;
        let mut beta = server_file(&found).unwrap().clone();
        (beta.id, beta.release_type) = (latest + 1, 2);
        found.files.push(beta);
        assert_eq!(
            server_file(&found).unwrap().id,
            latest + 1,
            "the Mods page still shows the newest file"
        );
        let library = r#"{"installedMods":[{"details":{"iD":1005639},"installedFile":{"iD":7000000,"fileDate":"2026.11.04-23.19.52"}}]}"#;
        let have = downloaded_files(library).remove(&1005639).unwrap();
        assert_eq!(
            (have.file, have.date.as_str()),
            (7000000, "2026.11.04-23.19.52"),
            "the game writes the file id as iD"
        );
        let update = mod_update(1005639, Some(&have), Some(&found)).unwrap();
        assert_eq!((update.have, update.latest, update.gone), (7000000, latest, false));
        assert!(!update.date.is_empty(), "the new file's date is kept for the log");
        assert_eq!(
            mod_update(
                1005639,
                Some(&Downloaded {
                    file: latest,
                    date: String::new()
                }),
                Some(&found)
            ),
            None,
            "up to date"
        );
        let release_installed = Downloaded {
            file: latest,
            date: String::new(),
        };
        let beta_only = mod_check(Some(&release_installed), true, Some(&found));
        assert_eq!((beta_only.freshness, beta_only.restart_eligible), (Freshness::UpdateReady, false));
        assert!(mod_check(Some(&have), true, Some(&found)).restart_eligible);
        let dated_only = Downloaded {
            file: 0,
            date: "2020-01-01T00:00:00Z".into(),
        };
        assert_eq!(
            mod_update(1005639, Some(&dated_only), Some(&found)),
            None,
            "an unknown id is never an update, whatever the dates say"
        );
        assert_eq!(mod_update(1005639, None, Some(&found)), None);
        let mut no_server_file = found.clone();
        no_server_file.files.retain(|file| !file.name.contains("windowsserver"));
        assert_eq!(mod_update(1005639, Some(&have), Some(&no_server_file)), None);
        assert!(
            mod_update(1005639, Some(&have), None).is_some_and(|gone| gone.gone),
            "CurseForge no longer offers it"
        );
        let unavailable = ModInfo { available: false, ..found };
        assert!(mod_update(1005639, Some(&have), Some(&unavailable)).is_some_and(|gone| gone.gone && gone.name == "Club ARK"));
    }

    #[test]
    fn an_unreadable_library_or_mods_folder_is_an_error_not_nothing_installed() {
        let dir = std::env::temp_dir().join(format!("hub-mod-scan-{}", std::process::id()));
        let server = Server {
            folder: dir.to_string_lossy().into_owned(),
            ..Server::default()
        };
        let library = library_path(&server);
        fs::create_dir_all(library.parent().unwrap()).unwrap();
        assert!(installed_files(&server).is_err(), "no library yet");
        fs::write(&library, "{\"installedMods\":[{\"details\":{\"iD\":7},\"installedFile\":{\"iD\":2").unwrap();
        assert!(installed_files(&server).unwrap_err().contains("couldn't be read"), "half written");
        fs::write(&library, r#"{"installedMods":[{"details":{"iD":7},"installedFile":{"iD":200}}]}"#).unwrap();
        assert!(
            installed_files(&server).unwrap_err().contains("mods folder"),
            "no mods folder to check against"
        );
        fs::create_dir_all(server.mods_dir().join("7_x")).unwrap();
        assert_eq!(installed_files(&server).unwrap().get(&7).map(|have| have.file), Some(200));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn other_servers_mods_only_ride_along_on_a_request_that_is_needed_anyway() {
        let own: Vec<u64> = (1..=3).collect();
        let others: Vec<u64> = (100..200).collect();
        assert_eq!(
            with_others(&own, &others).len(),
            MODS_PER_REQUEST,
            "filled to one request, never a second"
        );
        assert_eq!(with_others(&[2, 1, 2], &[1, 9]), [1, 2, 9], "no id twice");
        let many: Vec<u64> = (1..=60).collect();
        assert_eq!(
            with_others(&many, &others).len(),
            2 * MODS_PER_REQUEST,
            "a list that needs two requests fills the second"
        );
        let now = Instant::now();
        let mut answers = Answers {
            found: own.iter().map(|id| (*id, now, None)).collect(),
            failed: None,
        };
        assert_eq!(
            wanted_now(&answers, &own, &others, now),
            own,
            "all at hand: nothing is asked, so nothing can fail"
        );
        assert_eq!(
            wanted_now(&answers, &own, &others, now + SHARED_ANSWER).len(),
            MODS_PER_REQUEST,
            "old answers are asked again, with company"
        );
        answers.found.pop();
        assert_eq!(wanted_now(&answers, &own, &others, now).len(), MODS_PER_REQUEST);
    }

    #[test]
    fn one_curseforge_answer_serves_every_server_for_two_minutes() {
        let mut answers = Answers {
            found: Vec::new(),
            failed: None,
        };
        let asked = std::cell::Cell::new(0);
        let start = Instant::now();
        let fetch = |ids: &[u64]| {
            asked.set(asked.get() + 1);
            Ok(ids.iter().filter(|id| **id == 1005639).map(|_| public_sample()).collect())
        };
        assert_eq!(shared_by_id(&mut answers, &[1005639, 9], start, fetch).unwrap().len(), 1);
        assert_eq!(
            shared_by_id(&mut answers, &[9, 1005639], start + Duration::from_secs(60), fetch)
                .unwrap()
                .len(),
            1,
            "a mod CurseForge doesn't have is remembered too"
        );
        assert_eq!(asked.get(), 1, "the second server shares the first answer");
        shared_by_id(&mut answers, &[1005639], start + Duration::from_secs(121), fetch).unwrap();
        assert_eq!(asked.get(), 2, "an old answer is asked again");
        let later = start + Duration::from_secs(300);
        assert!(shared_by_id(&mut answers, &[1005639], later, |_| Err("CurseForge is busy.".into())).is_err());
        assert!(
            shared_by_id(&mut answers, &[1005639], later + Duration::from_secs(60), fetch).is_err(),
            "a busy CurseForge isn't asked again until the next round"
        );
        assert_eq!(asked.get(), 2);
        assert!(shared_by_id(&mut answers, &[1005639], later + Duration::from_secs(121), fetch).is_ok());
    }

    #[test]
    fn a_public_reply_gives_the_same_facts() {
        let found = public_sample();
        assert_eq!((found.id, found.main_file), (1005639, 7587683));
        let checked = mod_check(None, false, Some(&found));
        assert_eq!(checked.name.as_deref(), Some("Club ARK"));
        assert!(
            checked.facts.starts_with("By Sam  |  Updated Feb") && checked.facts.contains("2.6M downloads"),
            "{}",
            checked.facts
        );
        assert!(
            checked.facts.contains(&size_text(103496836)),
            "the size shown is the server file's: {}",
            checked.facts
        );
        assert_eq!(
            checked.website.as_deref(),
            Some("https://www.curseforge.com/ark-survival-ascended/mods/club-ark")
        );
        assert!(
            checked
                .picture
                .as_deref()
                .is_some_and(|url| url.starts_with("https://83374.media.forgecdn.net/")),
            "installed mods get their picture: {:?}",
            checked.picture
        );
    }

    #[test]
    fn a_mod_with_only_a_client_file_has_no_server_file_to_save() {
        let client_only: ModInfo =
            serde_json::from_str(r#"{"id":1,"name":"A","mainFileId":600,"latestFiles":[{"id":600,"fileName":"a.zip"}]}"#).unwrap();
        assert!(latest_file(&client_only).is_some(), "a client file is listed");
        assert!(downloadable_file(&client_only).is_err());
        let tools: ModInfo =
            serde_json::from_str(r#"{"id":1,"name":"A","latestFiles":[{"id":5,"fileName":"WindowsServerTools-xboxxs.zip"}]}"#).unwrap();
        assert!(
            downloadable_file(&tools).is_err(),
            "another word that starts the same is not a server file"
        );
        let named = |name: &str| ModFile {
            id: 1,
            name: name.into(),
            size: 0,
            date: String::new(),
            versions: Vec::new(),
            download_url: None,
            release_type: 0,
            hashes: Vec::new(),
        };
        for name in [
            "Mod-WindowsServer-Shipping.zip",
            "mod_windows_server_1.zip",
            "club ark-windowsserver 222.zip",
        ] {
            assert!(for_servers(&named(name)), "{name}");
        }
        for name in ["NotWindowsServer.zip", "WindowsServerTools-xboxxs.zip", "mod-windows.zip"] {
            assert!(!for_servers(&named(name)), "{name}");
        }
        let both: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A","mainFileId":600,"latestFiles":[{"id":600,"fileName":"a.zip"},{"id":599,"fileName":"a-WindowsServer.zip"}]}"#).unwrap();
        assert_eq!(downloadable_file(&both).unwrap().id, 599);
    }

    #[test]
    fn only_the_server_file_counts_as_an_update() {
        let found = public_sample();
        let state = |file| freshness(Some(&Downloaded { file, date: String::new() }), true, Some(&found));
        assert_eq!(
            state(7587681),
            Freshness::UpToDate,
            "the Xbox file of the same release has a higher ID"
        );
        assert_eq!(state(7140030), Freshness::UpdateReady);
        let old_style: ModInfo = serde_json::from_str(
            r#"{"id":1,"name":"A","mainFileId":600,"latestFiles":[{"id":500,"fileName":"a.zip"},{"id":600,"fileName":"b.zip"}]}"#,
        )
        .unwrap();
        assert!(
            server_file(&old_style).is_none(),
            "unidentified client files cannot prove a server update"
        );
        assert_eq!(
            freshness(
                Some(&Downloaded {
                    file: 500,
                    date: String::new()
                }),
                true,
                Some(&old_style)
            ),
            Freshness::Unknown
        );
        let official: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A","mainFileId":9,"latestFiles":[{"id":9,"fileName":"a-xboxxs.zip"},{"id":8,"fileName":"a-WindowsServer.zip"}]}"#).unwrap();
        assert_eq!(server_file(&official).unwrap().id, 8);
    }

    #[test]
    fn the_public_service_is_asked_politely_and_queued_mods_get_a_second_try() {
        let asked = std::cell::RefCell::new(Vec::new());
        let waits = std::cell::RefCell::new(Vec::new());
        let fetch = |id: u64| {
            asked.borrow_mut().push(id);
            let tries = asked.borrow().iter().filter(|seen| **seen == id).count();
            Ok(match id {
                2 => PublicReply::Missing,
                3 => PublicReply::Queued,
                4 if tries == 1 => PublicReply::Queued,
                _ => PublicReply::Found(serde_json::from_str(&format!(r#"{{"id":{id},"name":"A"}}"#)).unwrap()),
            })
        };
        let (found, queued) = public_by_id(&[1, 2, 3, 4], fetch, |time| waits.borrow_mut().push(time)).unwrap();
        assert_eq!(found.iter().map(|known| known.id).collect::<Vec<_>>(), [1, 4]);
        assert_eq!(queued, [3], "a queued mod isn't missing");
        let favourites = favourite_lookup(&[1, 2, 3, 4], found, queued);
        assert_eq!(favourites.missing, [2], "only the confirmed missing favourite can be removed");
        assert_eq!(favourites.queued, [3]);
        assert_eq!(favourites.found.iter().map(|m| m.id).collect::<Vec<_>>(), [1, 4]);
        assert_eq!(*asked.borrow(), [1, 2, 3, 4, 3, 4]);
        assert_eq!(waits.borrow().iter().filter(|time| **time == PUBLIC_QUEUE_WAIT).count(), 1);
        assert_eq!(waits.borrow().iter().filter(|time| **time == PUBLIC_PAUSE).count(), 6);
        waits.borrow_mut().clear();
        let (found, queued) = public_by_id(&[2], |_| Ok(PublicReply::Missing), |time| waits.borrow_mut().push(time)).unwrap();
        assert!(found.is_empty() && queued.is_empty());
        assert_eq!(*waits.borrow(), [PUBLIC_PAUSE], "nothing queued means no long wait");
        assert_eq!(public_by_id(&[1, 2], |_| Err("down".to_string()), |_| {}).unwrap_err(), "down");
    }

    #[test]
    #[ignore = "asks the real public service"]
    fn the_real_public_service_answers() {
        let (found, queued) = public_by_id(&[1005639, 999_999_999], public_mod, std::thread::sleep).unwrap();
        assert!(queued.is_empty());
        assert_eq!(found.len(), 1, "an unknown mod is left out");
        assert!(server_file(&found[0]).unwrap().name.contains("windowsserver"));
        let url = &found[0].logo.as_ref().expect("the public reply names a picture").thumbnail;
        let picture = thumbnail(url).expect("the picture downloads and decodes");
        let (width, height) = picture.dimensions();
        assert!(width.max(height) == THUMBNAIL, "shrunk to the shown size: {width}x{height}");
    }

    #[test]
    fn a_picture_fetched_once_comes_from_disk_after() {
        let dir = std::env::temp_dir().join(format!("hub-pictures-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let url = "https://media.example/1.png";
        let made = image::RgbaImage::from_pixel(128, 96, image::Rgba([10, 20, 30, 255]));
        let first = picture_in(&dir, 7, url, |_| Some(made.clone())).expect("downloaded");
        assert_eq!((first.0, first.1), (128, 96));
        let again = picture_in(&dir, 7, url, |_| panic!("a kept picture must not be downloaded again")).expect("read from disk");
        assert_eq!(again, first, "the kept picture is the same");
        assert!(
            picture_in(&dir, 7, "https://media.example/2.png", |_| None).is_none(),
            "a new link fetches the new picture"
        );
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .all(|e| e.path().extension().is_some_and(|x| x == "png")),
            "no half-written files are left"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_newest_pictures_are_kept() {
        let dir = std::env::temp_dir().join(format!("hub-picture-tidy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let start = std::time::SystemTime::now() - Duration::from_secs(100);
        for i in 0..5u64 {
            let file = fs::File::create(dir.join(format!("{i}.png"))).unwrap();
            file.set_modified(start + Duration::from_secs(i)).unwrap();
        }
        keep_newest(&dir, 3);
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["2.png", "3.png", "4.png"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pictures_download_several_at_once_in_the_order_shown() {
        use std::sync::{Arc, Mutex};
        let started = Arc::new(Mutex::new(Vec::new()));
        let got = Arc::new(Mutex::new(Vec::new()));
        let (s, g) = (started.clone(), got.clone());
        // How many fetches overlap, counted directly rather than timed, so a busy machine can't fail it.
        let (flying, most) = (
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let (f, m) = (flying.clone(), most.clone());
        let threads = fetch_in_order(
            (0..8).collect(),
            PICTURE_WORKERS,
            move |i: u32| {
                use std::sync::atomic::Ordering::SeqCst;
                s.lock().unwrap().push(i);
                m.fetch_max(f.fetch_add(1, SeqCst) + 1, SeqCst);
                std::thread::sleep(Duration::from_millis(100));
                f.fetch_sub(1, SeqCst);
                Some(i)
            },
            move |i| {
                g.lock().unwrap().push(i);
                true
            },
        );
        threads.into_iter().for_each(|t| t.join().unwrap());
        let most = most.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            most > 1 && most <= PICTURE_WORKERS,
            "pictures must not go back to one at a time: {most} at once"
        );
        // Workers take pictures in order but note them a moment later, so a few can swap places.
        // None can get ahead by more than the other workers in flight.
        let order = started.lock().unwrap().clone();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..8).collect::<Vec<_>>(), "each picture started once");
        assert!(
            order.iter().enumerate().all(|(place, i)| (*i as usize) < place + PICTURE_WORKERS),
            "started in the order shown: {order:?}"
        );
        assert_eq!(got.lock().unwrap().len(), 8);
        // Once the window has gone, the rest aren't fetched.
        let count = Arc::new(Mutex::new(0));
        let c = count.clone();
        fetch_in_order((0..20).collect(), 1, Some, move |_: u32| {
            *c.lock().unwrap() += 1;
            false
        })
        .into_iter()
        .for_each(|t| t.join().unwrap());
        assert_eq!(*count.lock().unwrap(), 1);
    }

    #[test]
    fn a_picture_that_claims_huge_dimensions_is_refused() {
        let encode = |width, height| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbaImage::new(width, height)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let small = decode_thumbnail(&encode(300, 200)).expect("an ordinary picture decodes");
        assert_eq!(small.dimensions(), (THUMBNAIL, THUMBNAIL * 2 / 3));
        assert!(decode_thumbnail(&encode(MAX_PICTURE_SIDE + 1, 1)).is_none());
        assert!(decode_thumbnail(b"not a picture").is_none());
        assert!(thumbnail("http://media.example/1.png").is_none(), "only secure links are fetched");
    }

    #[test]
    fn an_event_mod_code_with_spaces_is_still_kept() {
        let root = std::env::temp_dir().join(format!("hub-event-mod-{}", std::process::id()));
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1],
            ..Server::default()
        };
        server.events[0].is_mod = true;
        server.events[0].code = " 9 ".into();
        let dir = server.mods_dir();
        fs::create_dir_all(dir.join("9_event")).unwrap();
        assert!(clean_folder(&server, &[]).unwrap().removed.is_empty());
        assert!(dir.join("9_event").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_server_with_no_mods_asks_nobody() {
        assert!(check("", &Server::default(), || false).unwrap().is_empty());
    }

    #[test]
    fn the_update_message_fits_the_count() {
        assert!(updates_text(1, 0, true).contains("None are confirmed eligible"));
        assert!(updates_text(3, 2, true).contains("2 have newer full releases"));
        assert!(updates_text(3, 3, true).contains("Each affected mod has a newer full release"));
        assert!(updates_text(1, 1, false).contains("don't let it fetch"));
    }

    #[test]
    fn binary_sizes_are_compact_and_round_across_unit_boundaries() {
        assert_eq!(size_text(0), "Size unavailable");
        assert_eq!(size_text(1), "1 byte");
        assert_eq!(size_text(1023), "1023 bytes");
        assert_eq!(size_text(1024), "1 KiB");
        assert_eq!(size_text(1536), "1.5 KiB");
        assert_eq!(size_text((1 << 20) - 1), "1 MiB");
        assert_eq!(size_text(103_496_836), "98.7 MiB");
        assert_eq!(size_text(3 << 30), "3 GiB");
        assert_eq!(size_text(u64::MAX), "16 EiB");
    }

    #[test]
    fn download_counts_are_shortened() {
        assert_eq!(short_count(950.0), "950");
        assert_eq!(short_count(1500.0), "1.5k");
        assert_eq!(short_count(2_500_000.0), "2.5M");
    }

    #[test]
    fn excluded_categories_are_left_out() {
        let text = r#"[{"id":1,"name":"A","categories":[{"id":5,"name":"Maps"}]},{"id":2,"name":"B"}]"#;
        let found: Vec<ModInfo> = serde_json::from_str(text).unwrap();
        let kept = without_excluded(found, &[5]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, 2);
    }

    #[test]
    fn cleanup_keeps_mods_in_use() {
        let root = std::env::temp_dir().join(format!("hub-mods-{}", std::process::id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1],
            ..Server::default()
        };
        let dir = server.mods_dir();
        fs::create_dir_all(dir.join("1_keep")).unwrap();
        fs::create_dir_all(dir.join("2_old")).unwrap();
        assert_eq!(found_on_disk(&server).unwrap(), [2]);
        let result = clean_folder(&server, &[]).unwrap();
        assert_eq!(result.removed, [dir.join("2_old")]);
        assert!(result.failures.is_empty());
        assert!(dir.join("1_keep").exists());
        assert!(!dir.join("2_old").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_keeps_mods_named_only_in_the_launch_options() {
        let root = std::env::temp_dir().join(format!("hub-net03-{}", std::process::id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![],
            extra_args: r#"-MODS="5, 6-dev""#.into(),
            ..Server::default()
        };
        let dir = server.mods_dir();
        for name in ["5_a", "6_b", "7_c"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        assert_eq!(clean_folder(&server, &[]).unwrap().removed, [dir.join("7_c")]);
        assert!(dir.join("5_a").exists() && dir.join("6_b").exists() && !dir.join("7_c").exists());
        // Without the game downloading them, cleared mods wouldn't come back, so a clean start keeps them.
        let manual = Server {
            auto_managed_mods: false,
            ..server
        };
        assert!(clean_before_start(&manual, &[]).is_err());
        assert!(dir.join("5_a").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merging_keeps_the_targets_mods_and_replacing_matches_the_source() {
        let source = Server {
            mods: vec![1, 2],
            disabled_mods: vec![2],
            passive_mods: vec![1],
            mod_names: [(2, "Two".to_string())].into(),
            ..Server::default()
        };
        let target = Server {
            mods: vec![9, 2],
            dev_mods: vec![9],
            ..Server::default()
        };
        let mut merged = target.clone();
        sync_into(&source, &mut merged, false);
        assert_eq!(merged.mods, [9, 2, 1]);
        assert_eq!((merged.passive_mods.clone(), merged.dev_mods.clone()), (vec![1], vec![9]));
        assert!(
            merged.disabled_mods.is_empty(),
            "a mod the target already had keeps the target's settings"
        );
        assert_eq!(
            merged.mod_names.get(&2).map(String::as_str),
            Some("Two"),
            "a shared mod takes the source's details"
        );
        let mut replaced = target;
        sync_into(&source, &mut replaced, true);
        assert_eq!(
            (replaced.mods, replaced.disabled_mods, replaced.passive_mods, replaced.dev_mods),
            (vec![1, 2], vec![2], vec![1], vec![])
        );
        assert_eq!(replaced.mod_names.get(&2).map(String::as_str), Some("Two"));
    }

    #[test]
    fn a_clean_start_removes_only_loaded_mod_folders_and_their_records() {
        let root = std::env::temp_dir().join(format!("hub-clean-start-{}", std::process::id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1],
            ..Server::default()
        };
        assert_eq!(clean_before_start(&server, &[]), Ok(0), "no mods folder yet is nothing to clear");
        let dir = server.mods_dir();
        for name in ["1_keep", "2_old"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        fs::create_dir_all(dir.join("notes")).unwrap();
        fs::write(dir.join("3_file"), "x").unwrap();
        fs::create_dir_all(library_path(&server).parent().unwrap()).unwrap();
        fs::write(
            library_path(&server),
            r#"{"installedMods":[{"pathOnDisk":"83374/1_keep"},{"pathOnDisk":"83374\\2_old"}]}"#,
        )
        .unwrap();
        let names = |list: Vec<PathBuf>| {
            list.iter()
                .filter_map(|p| p.file_name()?.to_str().map(String::from))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(folders_to_clean(&dir).unwrap()), ["1_keep", "2_old"]);
        assert_eq!(clean_before_start(&server, &[]), Ok(1));
        assert!(dir.join("2_old").is_dir() && dir.join("notes").is_dir() && dir.join("3_file").is_file());
        assert_eq!(
            fs::read_to_string(library_path(&server)).unwrap(),
            r#"{"installedMods":[{"pathOnDisk":"83374\\2_old"}]}"#
        );
        let elsewhere = Server {
            folder: root.join("ShooterGame").to_string_lossy().into_owned(),
            ..server
        };
        assert!(
            !matches!(clean_before_start(&elsewhere, &[]), Ok(n) if n > 0),
            "a folder that isn't the server's own is never cleared"
        );
        assert!(dir.join("notes").is_dir());
        let relative = Server {
            folder: "ShooterGame\\..".into(),
            mods: vec![],
            ..Server::default()
        };
        assert!(clean_before_start(&relative, &[]).is_err(), "a relative folder is never trusted");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_part_failed_clean_start_keeps_the_library_a_twin_still_uses() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("hub-clean-start-twin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            mods: vec![1],
            ..Server::default()
        };
        let dir = server.mods_dir();
        for name in ["1_mine", "2_twins"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        fs::write(dir.join("1_mine").join("m.pak"), "x").unwrap();
        fs::create_dir_all(library_path(&server).parent().unwrap()).unwrap();
        fs::write(
            library_path(&server),
            r#"{"installedMods":[{"pathOnDisk":"83374/1_mine"},{"pathOnDisk":"83374/2_twins"}]}"#,
        )
        .unwrap();
        // Held open with no sharing, so this server's own mod can't go.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("1_mine").join("m.pak"))
            .unwrap();
        assert!(clean_before_start(&server, &[2]).is_err());
        drop(held);
        assert!(dir.join("2_twins").is_dir());
        let library = fs::read_to_string(library_path(&server)).expect("the twin's mods keep their library");
        assert!(library.contains("2_twins"), "{library}");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_reports_locked_unused_folders_separately_from_removed_folders() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("hub-mod-clean-fail-{}", crate::config::new_id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            ..Server::default()
        };
        let locked = server.mods_dir().join("1_locked");
        let removed = server.mods_dir().join("2_unused");
        fs::create_dir_all(&locked).unwrap();
        fs::create_dir_all(&removed).unwrap();
        fs::write(locked.join("mod.pak"), "data").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(locked.join("mod.pak"))
            .unwrap();
        let result = clean_folder(&server, &[]).unwrap();
        assert_eq!(result.removed, std::slice::from_ref(&removed));
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures[0].0, locked);
        assert!(!removed.exists());
        drop(held);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod browser_tests {
    use super::*;
    use crate::config::ModSearch;

    fn history(items: &[(&str, u32)]) -> Vec<ModSearch> {
        items
            .iter()
            .map(|(term, sort)| ModSearch {
                term: term.to_string(),
                sort: *sort,
                results: 1,
            })
            .collect()
    }

    #[test]
    fn a_repeated_search_moves_to_the_front_once() {
        let mut list = history(&[("dino", 2), ("Walls", 1), ("dino", 1)]);
        record_search(&mut list, "  DINO ", 2, 40, 20);
        assert_eq!(list.len(), 3, "the same words and sort replace the old one");
        assert_eq!((list[0].term.as_str(), list[0].sort, list[0].results), ("DINO", 2, 40));
        assert_eq!(list[2].term, "dino", "another sort is another search");
        assert_eq!(list[1].term, "Walls");
        record_search(&mut list, "Ärger", 1, 1, 20);
        record_search(&mut list, "ärger", 1, 2, 20);
        assert_eq!(
            list.iter().filter(|h| h.term.to_lowercase() == "ärger").count(),
            1,
            "case is ignored beyond plain letters"
        );
    }

    #[test]
    fn the_history_keeps_only_the_newest() {
        let mut list = Vec::new();
        for n in 0..30 {
            record_search(&mut list, &format!("search {n}"), 1, n, crate::config::MOD_SEARCHES_KEPT);
        }
        assert_eq!(list.len(), 20);
        assert_eq!(list[0].term, "search 29");
        assert_eq!(list[19].term, "search 10");
        record_search(&mut list, "", 3, 5, 20);
        assert_eq!(search_label(&list[0].term, list[0].sort), "Recently updated");
        assert_eq!(search_label("", 4), "Everything by a-z");
        assert_eq!(search_label(" boats ", 1), "boats");
    }

    #[test]
    fn favourites_toggle_on_and_off() {
        let mut list = vec![5];
        assert!(toggle_favourite(&mut list, 7));
        assert_eq!(list, [5, 7]);
        assert!(!toggle_favourite(&mut list, 5));
        assert_eq!(list, [7]);
    }

    #[test]
    fn page_sizes_fall_back_to_the_first() {
        assert_eq!(page_size(24), 24);
        assert_eq!(page_size(10), 12);
        assert_eq!(page_size(0), 12);
    }

    #[test]
    fn collection_names_are_safe_file_names() {
        assert_eq!(collection_name("  My pack  "), Ok("My pack".to_string()));
        assert_eq!(collection_name("v1.2 base"), Ok("v1.2 base".to_string()));
        let long = "x".repeat(61);
        for bad in [
            "",
            "   ",
            "a/b",
            "a\\b",
            "..",
            ".hidden",
            "end.",
            "a:b",
            "a?b",
            "CON",
            "con.txt",
            "Lpt1",
            "tab\tname",
            long.as_str(),
        ] {
            assert!(collection_name(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(collection_name(&"x".repeat(60)).is_ok());
        assert!(collection_name("Console").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn collections_save_load_merge_and_delete() {
        let dir = std::env::temp_dir().join(format!("hub-collections-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mods = vec![
            CollectionMod {
                id: 1,
                name: "One".into(),
                passive: true,
                ..Default::default()
            },
            CollectionMod {
                id: 2,
                name: "Two".into(),
                ..Default::default()
            },
        ];
        save_collection(&dir, "Beta", mods.clone()).unwrap();
        save_collection(&dir, "alpha", vec![]).unwrap();
        assert!(collection_exists(&dir, " beta ") && !collection_exists(&dir, "gamma") && !collection_exists(&dir, "../beta"));
        assert!(save_collection(&dir, "../evil", vec![]).is_err());
        fs::write(dir.join("notes.json"), "[1,2]").unwrap();
        let loaded = load_collections(&dir);
        assert_eq!(loaded.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["alpha", "Beta"]);
        assert_eq!(loaded[1].mods, mods);
        assert_eq!(loaded[1].file, "Beta");
        let text = fs::read_to_string(dir.join("Beta.json")).unwrap();
        assert!(
            text.contains("\"created\"") && text.contains("\"mods\"") && text.contains("\"id\": 1"),
            "{text}"
        );
        assert!(!text.contains("\"file\""));
        assert_eq!(
            missing_from(&loaded[1], &[2, 9]),
            [mods[0].clone()],
            "mods the server has are kept, not added twice"
        );
        assert!(delete_collection(&dir, "..\\x").is_err());
        assert!(delete_collection(&dir, "C:x").is_err());
        delete_collection(&dir, "Beta").unwrap();
        assert_eq!(load_collections(&dir).len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_markdown_list_names_each_mod() {
        let list = [
            MarkdownMod {
                id: 7,
                name: "Seven".into(),
                summary: "Adds\nseven  things".into(),
                link: "https://www.curseforge.com/ark-survival-ascended/mods/seven".into(),
            },
            MarkdownMod {
                id: 9,
                name: "Nine".into(),
                summary: String::new(),
                link: page_link(9, None),
            },
        ];
        let at = chrono::TimeZone::with_ymd_and_hms(&chrono::Local, 2026, 3, 4, 5, 6, 7).unwrap();
        let text = markdown_list(&list, at);
        assert!(text.starts_with("# ARK: Survival Ascended Mod List\n\nGenerated on: 2026-03-04 05:06:07\nTotal mods: 2\n\n## Seven\n**Mod ID:** 7\n**Description:** Adds seven things\n**Link:** [Seven](https://www.curseforge.com/ark-survival-ascended/mods/seven)\n\n"), "{text}");
        assert!(
            text.contains("## Nine\n**Mod ID:** 9\n**Link:** [Nine](https://www.curseforge.com/projects/9)\n\n"),
            "no summary leaves no description line: {text}"
        );
        assert_eq!(markdown_file_name(at), "ModList_20260304_050607.md");
    }

    #[test]
    fn markdown_names_cannot_change_the_layout() {
        let list = [MarkdownMod {
            id: 1,
            name: "# Big *bold* [x](y)\nnext".into(),
            summary: "- item <b>html</b> a_b".into(),
            link: page_link(1, None),
        }];
        let text = markdown_list(&list, chrono::Local::now());
        assert!(
            text.contains("## \\# Big \\*bold\\* \\[x\\](y) next\n**Mod ID:** 1\n**Description:** \\- item \\<b\\>html\\</b\\> a\\_b\n"),
            "{text}"
        );
        assert_eq!(markdown_url(" https://x.com/a b(c)<d>\n"), "https://x.com/a%20b%28c%29%3Cd%3E");
    }

    #[test]
    fn windows_device_names_are_refused() {
        for bad in ["CON.", "con .txt", "COM\u{b9}", "lpt9", "conin$", "NUL.x"] {
            assert!(collection_name(bad).is_err(), "{bad:?} should be refused");
        }
        for fine in ["COM10", "COM", "Auxiliary", "CON1"] {
            assert!(collection_name(fine).is_ok(), "{fine:?} should be allowed");
        }
    }

    #[test]
    fn damaged_collection_files_are_skipped() {
        let dir = std::env::temp_dir().join(format!("hub-collections-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("garbage.json"), [0xff, 0xfe, 0, 1]).unwrap();
        fs::write(dir.join("cut.json"), "{\"name\":\"Cut\",\"mods\":[{\"id\":").unwrap();
        fs::write(dir.join("wrong.json"), r#"{"name":"W","mods":[{"id":"x"}]}"#).unwrap();
        fs::write(dir.join("bom.json"), "\u{feff}{\"name\":\"Bom\",\"mods\":[{\"id\":3}]}").unwrap();
        fs::write(dir.join("nameless.json"), r#"{"mods":[{"id":4}]}"#).unwrap();
        fs::write(dir.join("big.json"), vec![b' '; MAX_COLLECTION_FILE as usize + 1]).unwrap();
        let names: Vec<String> = load_collections(&dir).into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["Bom", "nameless"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_result_card_line_is_worked_out_once() {
        let mut found: ModInfo = serde_json::from_str(
            r#"{"id":4,"name":"A","downloadCount":2500,"authors":[{"name":"Sam"}],"latestFiles":[{"fileLength":1048576}]}"#,
        )
        .unwrap();
        fill(&mut found);
        assert_eq!(found.line, format!("By Sam{FACT_GAP}2.5k downloads{FACT_GAP}1 MiB"));
        assert!(found.details.starts_with("Mod ID 4") && !found.details.contains('|'));
        let mut bare: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A"}"#).unwrap();
        fill(&mut bare);
        assert!(bare.line.starts_with("0 downloads"), "{}", bare.line);
    }

    #[test]
    fn download_pages_are_secure_and_capped() {
        let links: Vec<String> = (0..30)
            .map(|n| format!("https://www.curseforge.com/{n}"))
            .chain(["http://insecure".to_string()])
            .collect();
        let pages = pages_to_open(&links);
        assert_eq!(pages.len(), MAX_PAGES);
        assert_eq!(pages[0], "https://www.curseforge.com/0");
        assert!(pages_to_open(&["http://a".to_string(), "file:///c:/x".to_string()]).is_empty());
        assert_eq!(page_link(3, Some("https://curseforge.com/b")), "https://curseforge.com/b");
        assert_eq!(page_link(3, Some("http://a/b")), "https://www.curseforge.com/projects/3");
    }

    #[test]
    fn the_details_list_uses_what_the_search_returned() {
        let found: ModInfo = serde_json::from_str(r#"{"id":4,"name":"A","downloadCount":2500,"authors":[{"name":"Sam"}],"categories":[{"id":1,"name":"Maps"},{"id":2,"name":"Tools"}],
            "mainFileId":6,"latestFiles":[{"id":6,"fileName":"a-windowsserver.zip","fileLength":1048576,"fileDate":"2025-06-15T12:00:00Z"}]}"#).unwrap();
        let lines = detail_lines(&found);
        let get = |label: &str| lines.iter().find(|(l, _)| *l == label).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("Author"), "Sam");
        assert_eq!(get("Downloads"), "2.5k");
        assert_eq!(get("File size"), "1 MiB");
        assert_eq!(get("Categories"), "Maps, Tools");
        assert!(get("Last updated").contains("2025"));
        let bare: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A"}"#).unwrap();
        let bare = detail_lines(&bare);
        assert!(bare.contains(&("Author", "Unknown".to_string())) && bare.contains(&("Categories", "None".to_string())));
    }

    #[test]
    fn preview_and_copy_mods_handle_merge_replace_filters_order_dedup_and_names() {
        let source = Server {
            mods: vec![0, 10, 20, 10, 30, 40],
            disabled_mods: vec![30, 999],
            passive_mods: vec![20, 20],
            dev_mods: vec![40],
            mod_names: [
                (10, "ActiveTen".to_string()),
                (20, "PassiveTwenty".to_string()),
                (30, "DisabledThirty".to_string()),
                (40, "DevForty".to_string()),
            ]
            .into(),
            ..Server::default()
        };
        let target = Server {
            mods: vec![50, 20],
            disabled_mods: vec![50, 888],
            mod_names: [(50, "TargetFifty".to_string()), (20, "OldTwenty".to_string())].into(),
            ..Server::default()
        };

        // Merge with all flags included keeps target's order & flags for 50 and 20, appends 10, 30, 40 in source order.
        let mut merged = target.clone();
        let preview = preview_mod_copy(&source, &merged, ModCopyOptions::default());
        assert_eq!(preview.selected_count, 4);
        assert!(preview.would_change);
        assert_eq!(preview.added.iter().map(|i| i.id).collect::<Vec<_>>(), [10, 30, 40]);
        assert_eq!(preview.kept.iter().map(|i| i.id).collect::<Vec<_>>(), [50, 20]);
        assert!(preview.removed.is_empty());
        assert!(preview.skipped.is_empty());
        let applied = copy_mods_into(&source, &mut merged, ModCopyOptions::default());
        assert_eq!(applied, preview);
        assert_eq!(merged.mods, [50, 20, 10, 30, 40]);
        assert_eq!(merged.disabled_mods, [50, 30], "orphan 888 cleaned, target 20 keeps active flag");
        assert!(merged.passive_mods.is_empty(), "existing target 20 stays non-passive in merge");
        assert_eq!(merged.dev_mods, [40]);
        assert_eq!(merged.mod_names.get(&20).map(String::as_str), Some("PassiveTwenty"));
        assert_eq!(merged.mod_names.get(&10).map(String::as_str), Some("ActiveTen"));

        // Running merge again on already-merged target is a no-op.
        let again = preview_mod_copy(&source, &merged, ModCopyOptions::default());
        assert!(!again.would_change);
        assert!(again.added.is_empty());

        // Replace excluding passive and disabled only copies active 10 and dev 40, removing 50 and 20.
        let opts = ModCopyOptions {
            replace: true,
            include_passive: false,
            include_disabled: false,
            include_dev: true,
        };
        let mut replaced = target.clone();
        let preview = preview_mod_copy(&source, &replaced, opts);
        assert_eq!(preview.selected_count, 2);
        assert!(preview.would_change);
        assert_eq!(preview.added.iter().map(|i| i.id).collect::<Vec<_>>(), [10, 40]);
        assert!(preview.kept.is_empty());
        assert_eq!(preview.removed.iter().map(|i| i.id).collect::<Vec<_>>(), [50, 20]);
        assert_eq!(preview.skipped.iter().map(|i| i.id).collect::<Vec<_>>(), [20, 30]);
        copy_mods_into(&source, &mut replaced, opts);
        assert_eq!(replaced.mods, [10, 40]);
        assert!(replaced.disabled_mods.is_empty());
        assert!(replaced.passive_mods.is_empty());
        assert_eq!(replaced.dev_mods, [40]);
        assert_eq!(replaced.mod_names.len(), 2);

        // Replace preserves target's cached name for kept IDs when source lacks a name, and detects order/flag-only changes.
        let unnamed_source = Server {
            mods: vec![20, 50],
            passive_mods: vec![20],
            ..Server::default()
        };
        let replace_all = ModCopyOptions {
            replace: true,
            ..ModCopyOptions::default()
        };
        let mut reordered = target.clone();
        let p = preview_mod_copy(&unnamed_source, &reordered, replace_all);
        assert!(p.would_change, "order and flag change must set would_change even with same IDs");
        assert!(p.added.is_empty() && p.removed.is_empty());
        assert_eq!(p.kept.iter().map(|i| i.id).collect::<Vec<_>>(), [20, 50]);
        copy_mods_into(&unnamed_source, &mut reordered, replace_all);
        assert_eq!(reordered.mods, [20, 50]);
        assert_eq!(reordered.passive_mods, [20]);
        assert!(reordered.disabled_mods.is_empty());
        assert_eq!(reordered.mod_names.get(&50).map(String::as_str), Some("TargetFifty"));
        assert!(!preview_mod_copy(&unnamed_source, &reordered, replace_all).would_change);

        // Empty source or 0 matching mods never wipes target.
        let empty = Server::default();
        let mut untouched = target.clone();
        let empty_preview = copy_mods_into(&empty, &mut untouched, replace_all);
        assert_eq!(empty_preview.selected_count, 0);
        assert!(!empty_preview.would_change);
        assert!(empty_preview.removed.is_empty());
        assert_eq!(untouched.mods, target.mods);

        let only_passive = Server {
            mods: vec![20],
            passive_mods: vec![20],
            ..Server::default()
        };
        let filtered_out = ModCopyOptions {
            replace: true,
            include_passive: false,
            ..ModCopyOptions::default()
        };
        let mut untouched2 = target.clone();
        let none_matched = copy_mods_into(&only_passive, &mut untouched2, filtered_out);
        assert_eq!(none_matched.selected_count, 0);
        assert!(!none_matched.would_change);
        assert_eq!(none_matched.skipped.len(), 1);
        assert_eq!(untouched2.mods, target.mods);
    }

    #[test]
    fn shared_by_id_deduplicates_duplicate_requested_ids() {
        let mut answers = Answers {
            found: Vec::new(),
            failed: None,
        };
        let now = Instant::now();
        let mut asked = Vec::new();
        let found = shared_by_id(&mut answers, &[42, 42, 99, 42], now, |ids| {
            asked = ids.to_vec();
            Ok(ids
                .iter()
                .map(|&id| serde_json::from_str::<ModInfo>(&format!(r#"{{"id":{id},"name":"Mod {id}"}}"#)).unwrap())
                .collect())
        })
        .unwrap();
        assert_eq!(asked, [42, 99]);
        assert_eq!(answers.found.len(), 2);
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn fill_uses_the_server_file_size_not_just_the_first_platform_file() {
        let mut found: ModInfo = serde_json::from_str(
            r#"{"id":4,"name":"A","downloadCount":2500,"authors":[{"name":"Sam"}],"latestFiles":[
                {"id":10,"fileName":"a-ps5.zip","fileLength":2097152},
                {"id":11,"fileName":"a-windowsserver.zip","fileLength":1048576}
            ]}"#,
        )
        .unwrap();
        fill(&mut found);
        assert_eq!(found.line, format!("By Sam{FACT_GAP}2.5k downloads{FACT_GAP}1 MiB"));
    }

    #[test]
    fn mod_pages_only_open_trusted_curseforge_links() {
        let links = vec![
            "https://curseforge.com/ok".to_string(),
            "https://curseforge.com/bad space".to_string(),
            "https://curseforge.com/bad\nline".to_string(),
            "https://www.curseforge.com@untrusted.invalid/mod".to_string(),
            "https://curseforge.com.untrusted.invalid/mod".to_string(),
            "https://untrusted.invalid\\@curseforge.com/mod".to_string(),
            "https://curseforge.com:8443/mod".to_string(),
        ];
        assert_eq!(pages_to_open(&links), ["https://curseforge.com/ok"]);
        for url in &links[1..] {
            assert_eq!(page_link(3, Some(url)), "https://www.curseforge.com/projects/3");
        }
    }

    #[test]
    fn folder_ids_skips_non_directories_and_broken_symlinks() {
        let dir = crate::paths::TestDir::new("mods-folder-ids");
        fs::create_dir_all(dir.join("928793_12345")).unwrap();
        fs::write(dir.join("928794_12345"), b"not a folder").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("missing-target"), dir.join("928795_12345")).unwrap();
        let ids = folder_ids(&dir).unwrap();
        assert_eq!(ids, vec![928793]);
    }
}
