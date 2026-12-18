//! The game's own words on its official servers, read from its status page.
use super::*;

const OFFICIAL_STATUS_URL: &str = "https://cdn2.arkdedicated.com/asa/officialserverstatus.ini";
const OFFICIAL_STATUS_MARK: &str = "ARK Official Server Network Status:";
pub(super) const OFFICIAL_STATUS_EVERY: Duration = Duration::from_secs(10 * 60);
const OFFICIAL_STATUS_WAIT: Duration = Duration::from_secs(10);
const OFFICIAL_STATUS_LIMIT: u64 = 256 * 1024;
const OFFICIAL_STATUS_MISSES: u32 = 3;
pub(super) const OFFICIAL_STATUS_FAILED: &str = "Unable to retrieve status";
/// The most characters of the status that are kept.
const OFFICIAL_STATUS_TEXT: usize = 160;

/// The text after "ARK Official Server Network Status:" on its line, without any `<...>` tags.
pub(super) fn parse_official_status(page: &str) -> String {
    let Some(rest) = page
        .lines()
        .find_map(|line| line.split_once(OFFICIAL_STATUS_MARK).map(|(_, after)| after))
    else {
        return "Unknown".to_string();
    };
    let mut text = String::new();
    let mut tail = rest;
    // A tag is "<" up to the next ">"; a "<" with no ">" after it is just text.
    while let Some(open) = tail.find('<') {
        match tail[open..].find('>') {
            Some(close) => {
                text.push_str(&tail[..open]);
                tail = &tail[open + close + 1..];
            }
            None => break,
        }
    }
    text.push_str(tail);
    // The page is somebody else's, so a long line can't fill the window.
    text.trim().chars().take(OFFICIAL_STATUS_TEXT).collect()
}

impl Engine {
    /// The status line of ARK's official servers, as the page says it. None until the first answer.
    pub fn official_status(&self) -> Option<String> {
        lock(&self.official_status).as_ref().map(|(text, _)| text.clone())
    }

    /// Reads the status page. Failed reads keep the last answer until three in a row have failed.
    pub(super) fn refresh_official_status(&self, misses: &mut u32) {
        let text = net::http()
            .get(OFFICIAL_STATUS_URL)
            .config()
            .timeout_global(Some(OFFICIAL_STATUS_WAIT))
            .build()
            .call()
            .ok()
            .and_then(|mut reply| reply.body_mut().with_config().limit(OFFICIAL_STATUS_LIMIT).read_to_string().ok());
        self.store_official_status(text, misses);
    }

    pub(super) fn store_official_status(&self, text: Option<String>, misses: &mut u32) {
        let mut stored = lock(&self.official_status);
        match text {
            Some(text) => {
                *misses = 0;
                *stored = Some((parse_official_status(&text), Instant::now()));
            }
            None => {
                *misses += 1;
                if *misses >= OFFICIAL_STATUS_MISSES {
                    *stored = Some((OFFICIAL_STATUS_FAILED.to_string(), Instant::now()));
                }
            }
        }
    }
}
