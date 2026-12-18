//! What the screens say about Mesa, the same whether or not this system can fetch it.

/// How big the download is, for the page that shows its progress.
pub const DOWNLOAD_SIZE: u64 = 55_815_794;
/// Where a person can get the same file.
pub const DOWNLOAD_PAGE: &str = "https://github.com/pal1000/mesa-dist-win/releases/tag/26.2.6";

/// How far fetching Mesa has got in this run.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Fetch {
    /// Not asked for: there is a graphics card, or Mesa is already here.
    Idle,
    /// With the bytes that have arrived.
    Downloading(u64),
    Unpacking,
    /// In place: used now if the window hasn't opened yet, otherwise from the next start.
    Ready,
    Failed(String),
}
