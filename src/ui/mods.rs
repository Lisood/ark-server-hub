//! Installed mods and the CurseForge browser.
use super::dialogs::{actions, finished_pick, start_pick, Dialog, Picker};
use super::theme::*;
use super::{App, Page, View};
mod list_file;
use crate::config::{Server, MOD_PAGE_SIZES, MOD_SEARCHES_KEPT, MOD_SEARCHES_SHOWN};
use crate::mods::{self, Category, Freshness, ModCheck, ModInfo, Query, FACT_GAP, FACT_SEPARATOR, SORTS};
#[cfg(test)]
use crate::mods::{parse_mod_list, read_mod_list_file};
use crate::mods::{ModImportPreview, ModImportSource};
use eframe::egui::containers::menu::MenuButton;
use eframe::egui::{self, RichText, Ui};
use list_file::saved_list;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const STOP_FIRST: &str = "Stop the server first";
const TICK_FIRST: &str = "Tick a mod first";
const LOCKED: &str = "Settings are locked while the server runs. Unlock them to change this";
const CHECK_AGAIN: Duration = Duration::from_secs(10 * 60);
const PLAYSTATION_LIMIT: u64 = 30 * 1024 * 1024 * 1024;
const XBOX_LIMIT: u64 = 60 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Show {
    All,
    On,
    Off,
    Updates,
}

fn looks_like_plugin_query(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if ["plugin", "arkapi", "asaapi", "arkshop", "permissions", "server api"]
        .iter()
        .any(|term| lower.contains(term))
    {
        return true;
    }
    lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|word| matches!(word, "api" | "dll"))
}

/// What the toast says after a bulk change.
fn bulk_text(what: mods::Bulk, count: usize) -> String {
    let mods = plural(count, "mod");
    match what {
        mods::Bulk::On => format!("Turned on {mods}"),
        mods::Bulk::Off => format!("Turned off {mods}"),
        mods::Bulk::Passive => format!("Made {mods} passive"),
        mods::Bulk::Normal => format!("Made {mods} normal"),
        mods::Bulk::Remove => format!("Removed {mods}"),
    }
}

/// What a mod's last check says, in words and a colour.
fn freshness_text(freshness: &Freshness) -> (&'static str, egui::Color32) {
    match freshness {
        Freshness::UpToDate => ("Up to date", GOOD),
        Freshness::UpdateReady => ("Update available", WARN),
        Freshness::NotDownloaded => ("Not downloaded yet", MUTED),
        Freshness::Unknown => ("Version unknown", MUTED),
        Freshness::Gone => ("Not on CurseForge", BAD),
    }
}

fn next_start_updates(server: &Server, checks: &HashMap<u64, ModCheck>) -> (usize, bool) {
    let line = crate::launch::arguments(server);
    let Some((loaded, dev)) = crate::launch::managed_mods(&line) else {
        return (0, false);
    };
    let loaded: HashSet<_> = loaded.into_iter().collect();
    let dev: HashSet<_> = dev.into_iter().collect();
    let disabled: HashSet<_> = server.disabled_mods.iter().copied().collect();
    let eligible = server
        .mods
        .iter()
        .filter(|&&id| {
            !disabled.contains(&id)
                && loaded.contains(&id)
                && !dev.contains(&id)
                && checks
                    .get(&id)
                    .is_some_and(|c| c.freshness == Freshness::UpdateReady && c.restart_eligible)
        })
        .count();
    (eligible, true)
}

type ServerChange = Box<dyn FnOnce(&mut Server)>;

/// The installed mod a row's menu is for.
struct ModMenu<'a> {
    id: u64,
    name: &'a str,
    url: Option<&'a str>,
    passive: bool,
    first: bool,
    last: bool,
    locked: bool,
}

/// What was picked in it.
#[derive(Default)]
struct ModMenuPick {
    rename: bool,
    remove: bool,
    change: Option<ServerChange>,
}

/// A mod row's menu, on right click and behind its "..." button.
fn mod_row_menu(ui: &mut Ui, row: &ModMenu, picked: &mut ModMenuPick) {
    let ModMenu { id, passive, locked, .. } = *row;
    let why = if locked { LOCKED } else { "" };
    picked.rename |= menu_item_if(ui, !locked, "Rename", why);
    if menu_item(ui, "Copy name") {
        ui.ctx().copy_text(row.name.to_string());
    }
    if menu_item(ui, "Copy mod ID") {
        ui.ctx().copy_text(id.to_string());
    }
    if let Some(url) = row.url {
        if menu_item(ui, "Open on CurseForge") {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
    }
    menu_line(ui);
    if menu_item_if(ui, !locked, if passive { "Make a normal mod" } else { "Make a passive mod" }, why) {
        picked.change = Some(Box::new(move |s| Server::set_mod_flag(&s.mods, &mut s.passive_mods, id, !passive)));
    }
    if menu_item_if(ui, !row.first && !locked, "Load first", why) {
        picked.change = Some(Box::new(move |s| load_at_end(&mut s.mods, id, true)));
    }
    if menu_item_if(ui, !row.last && !locked, "Load last", why) {
        picked.change = Some(Box::new(move |s| load_at_end(&mut s.mods, id, false)));
    }
    menu_line(ui);
    picked.remove |= menu_danger(ui, !locked, "Remove", why);
}

/// Swaps two mods in the load order. By ID, as the list drawn can be older than the one changed.
fn swap_mods(list: &mut [u64], one: u64, other: u64) {
    let at = |id: u64| list.iter().position(|m| *m == id);
    if let (Some(one), Some(other)) = (at(one), at(other)) {
        list.swap(one, other);
    }
}

/// Puts a mod first or last in the load order, if it is still on the list.
fn load_at_end(list: &mut [u64], id: u64, first: bool) {
    match list.iter().position(|m| *m == id) {
        Some(at) if first => list[..=at].rotate_right(1),
        Some(at) => list[at..].rotate_left(1),
        None => {}
    }
}

/// Parse a comma-separated list of distinct mod IDs.
fn parse_ids(text: &str) -> Option<Vec<u64>> {
    let mut ids: Vec<u64> = Vec::new();
    let mut seen = HashSet::new();
    for part in text.split([',', '\r', '\n']).map(str::trim).filter(|p| !p.is_empty()) {
        let id: u64 = part.parse().ok().filter(|id| *id > 0)?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    (!ids.is_empty()).then_some(ids)
}

/// True for a name nobody chose: none yet, blank, or the numbered one a CSV import gives.
fn stand_in(name: Option<&String>) -> bool {
    name.is_none_or(|n| n.trim().is_empty() || n.starts_with("Imported Mod "))
}

fn fill_mod_names(server: &mut Server, endpoint: &str, names: Vec<(u64, String)>) -> bool {
    if server.endpoint != endpoint {
        return false;
    }
    let installed: HashSet<_> = server.mods.iter().copied().collect();
    let mut changed = false;
    for (id, name) in names {
        if installed.contains(&id) && stand_in(server.mod_names.get(&id)) {
            server.mod_names.insert(id, name);
            changed = true;
        }
    }
    changed
}

/// The "Updated <date>" piece of a CurseForge facts line, the one fact an installed row has room for.
fn updated_fact(facts: &str) -> Option<&str> {
    facts.split(FACT_SEPARATOR).find(|piece| piece.starts_with("Updated "))
}

/// One installed mod as the copy-list commands see it.
struct ModRow {
    id: u64,
    name: String,
    on: bool,
    passive: bool,
    dev: bool,
    updated: String,
    link: String,
}

/// Held for one change of the collections folder and the read after it, or an earlier change could land after a
/// later one's read and the list would show what is gone.
static COLLECTIONS_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What happens to the collections folder before it is read again.
enum CollectionChange {
    Delete(String),
    Save(String, Vec<mods::CollectionMod>),
}

#[derive(Clone, Copy)]
enum CopyAs {
    Names,
    Ids,
    Links,
    Table,
}

/// The text the "Copy the list" commands put on the clipboard, one mod per line in load order.
/// Quote every CSV cell and double embedded quotes so names can include commas.
fn list_text(rows: &[ModRow], what: CopyAs) -> String {
    let cell = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    let yes = |on: bool| if on { "True" } else { "False" };
    match what {
        CopyAs::Names => rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>().join("\n"),
        CopyAs::Ids => rows.iter().map(|r| r.id.to_string()).collect::<Vec<_>>().join("\n"),
        CopyAs::Links => rows.iter().map(|r| r.link.clone()).collect::<Vec<_>>().join("\n"),
        CopyAs::Table => {
            let header = ["Mod Name", "Mod ID", "Enabled", "Passive", "Dev Mode", "Last Updated", "Link"]
                .map(cell)
                .join(",");
            let lines = rows.iter().map(|r| {
                [
                    cell(&r.name),
                    cell(&r.id.to_string()),
                    cell(yes(r.on)),
                    cell(yes(r.passive)),
                    cell(yes(r.dev)),
                    cell(&r.updated),
                    cell(&r.link),
                ]
                .join(",")
            });
            std::iter::once(header).chain(lines).collect::<Vec<_>>().join("\n") + "\n"
        }
    }
}

/// "just now", "5 min ago", for when mods were last checked.
fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".to_string(),
        60..3600 => format!("{} min ago", seconds / 60),
        _ => format!("{} h ago", seconds / 3600),
    }
}

/// A tight card for list rows, so a long mod list doesn't need endless scrolling.
pub(super) fn row_frame(ui: &mut Ui, dim: bool, add: impl FnOnce(&mut Ui)) {
    framed_row(ui, dim, egui::Margin::symmetric(14, 10), add);
}

/// The same row with less room around it, for the one line a mod takes in the List view.
fn compact_frame(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    framed_row(ui, false, egui::Margin::symmetric(10, 4), add);
}

fn framed_row(ui: &mut Ui, dim: bool, margin: egui::Margin, add: impl FnOnce(&mut Ui)) {
    let fill = if dim { MAIN } else { CARD };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, LINE))
        .corner_radius(PANEL_RADIUS)
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(2.0);
}

/// The picture in the List view, small enough for one line.
const LIST_PICTURE: f32 = 28.0;

/// What a click on a result changed, applied once the list is drawn.
#[derive(Default)]
struct BrowseActs {
    add: Option<(u64, String)>,
    remove: Option<u64>,
    star: Option<u64>,
    details: Option<ModInfo>,
}

/// Escape closes only the pop-up on top, so stacked pop-ups close one at a time.
fn escaped<T>(ctx: &egui::Context, shown: &ModalShown<T>) -> bool {
    shown.is_top_modal && !shown.any_popup_open && ctx.input(|i| i.key_pressed(egui::Key::Escape))
}

/// A star that is filled and lit when the mod is a favourite.
fn star_button(ui: &mut Ui, on: bool, name: &str) -> egui::Response {
    let (mark, colour, tip) = if on {
        (icon::STARRED, ACCENT, "Remove from favourites")
    } else {
        (icon::STAR, MUTED, "Add to favourites")
    };
    let response = ui.add(egui::Button::new(RichText::new(mark).color(colour))).on_hover_text(tip);
    label_favourite(&response, on, name);
    response
}

fn label_favourite(response: &egui::Response, on: bool, name: &str) {
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::accesskit::Role::CheckBox,
            response.enabled(),
            on,
            format!("Favourite: {name}"),
        )
    });
}

const RESULT_PICTURE: f32 = mods::CARD_IMAGE_POINTS as f32;

/// A rounded square holding the mod's picture, or its initials until one arrives.
/// Fit the full image without stretching or cropping.
fn mod_picture(ui: &mut Ui, picture: Option<&egui::TextureHandle>, name: &str, size: f32, bright: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    match picture {
        Some(picture) => {
            let fit = egui::Rect::from_center_size(rect.center(), zoomed(picture.size_vec2(), size));
            // A turned-off mod's picture is faded, as its name is.
            let tint = if bright { UNTINTED } else { FADED };
            egui::Image::new((picture.id(), fit.size()))
                .corner_radius(6)
                .tint(tint)
                .paint_at(ui, fit);
        }
        None => paint_badge(ui.painter(), rect, name, bright),
    }
}

/// The largest size with the picture's own shape that fits in a square of `side`.
fn zoomed(picture: egui::Vec2, side: f32) -> egui::Vec2 {
    if picture.x <= 0.0 || picture.y <= 0.0 {
        return egui::Vec2::splat(side);
    }
    picture * (side / picture.x.max(picture.y))
}

pub struct ModsState {
    add_id: String,
    /// Someone came for the mod update options, which are folded while all of them are off.
    updates_wanted: bool,
    query: Query,
    /// Shared, so the browser can hold the page it draws without copying it every frame.
    results: Arc<Vec<ModInfo>>,
    searching: Option<Receiver<Result<mods::SearchPage, String>>>,
    // The text box can change before a request returns. Compare the query actually submitted.
    in_flight: Option<Query>,
    pagination: mods::Pagination,
    categories: Vec<Category>,
    loading_categories: Option<Receiver<Result<Vec<Category>, String>>>,
    sizes: HashMap<u64, u64>,
    sizing: Option<Receiver<HashMap<u64, u64>>>,
    /// The server and mod list the sizes were measured for, so adding, removing or importing mods measures again.
    sizes_for: Option<(usize, Vec<u64>)>,
    /// Unrelated requests can finish in any order. Keep their errors with the controls that can retry them.
    error: String,
    favourites_error: String,
    categories_error: String,
    list_filter: String,
    /// Which mods the list shows: all, turned on, turned off or with an update.
    show: Show,
    /// The mod whose name is being typed over, and the text so far.
    renaming: Option<(u64, String)>,
    categories_tried: Option<String>,
    connection: Option<String>,
    searched: bool,
    /// Mod pictures by mod ID, shared by the installed list and the browser.
    pictures: HashMap<u64, egui::TextureHandle>,
    /// Mods whose picture was already asked for, so a missing one isn't fetched again and again.
    pictures_asked: HashSet<u64>,
    /// The list the pictures are held for; when another shows, the rest are freed.
    pictures_for: PictureView,
    /// Moves on when the pictures are freed, so fetches for a list no longer shown stop.
    picture_round: Arc<std::sync::atomic::AtomicU64>,
    /// Moves on when another server shows, so its size count and update check stop.
    server_round: Arc<std::sync::atomic::AtomicU64>,
    /// Every fetch sends here, so a new search doesn't cut off pictures still on their way to the list.
    picture_tx: Sender<(u64, usize, usize, Vec<u8>)>,
    picture_rx: Receiver<(u64, usize, usize, Vec<u8>)>,
    checks: HashMap<u64, ModCheck>,
    checking: Option<Receiver<Result<HashMap<u64, ModCheck>, String>>>,
    checked_at: Option<Instant>,
    /// The mods the last update check covered. A set, as every frame asks about each mod in a list that can be thousands long.
    asked: HashSet<u64>,
    /// How far apart installed rows are, from the last ones drawn. Rows off screen are skipped using it.
    row_stride: Option<f32>,
    /// What each installed row measured when it was last drawn, by mod ID.
    row_heights: HashMap<u64, f32>,
    /// A hash of the mod list `row_heights` was last pruned against.
    row_heights_for: Option<u64>,
    /// Measured heights of browse/favourites result cards, indexed by position on the current page.
    browse_stride: Option<f32>,
    browse_heights: Vec<Option<f32>>,
    browse_heights_key: Option<(bool, bool, u32, usize, usize)>,
    check_error: String,
    /// The Sync to other servers pop-up, while it's open.
    sync: Option<SyncMods>,
    /// Select mode: tick boxes show on the list, and these are the mods ticked so far.
    picking: bool,
    picked: HashSet<u64>,
    /// A bulk removal is waiting for a yes.
    removing_picked: bool,
    /// The mods a save-to-folder run is for, by the server's endpoint, once its folder is being chosen. The
    /// folder box is kept for the server it was opened on, so these stay while another server is shown.
    download_ids: HashMap<String, Vec<u64>>,
    /// The save-to-folder run in progress or just finished, and its folder.
    download: Option<(Arc<mods::DownloadJob>, std::path::PathBuf)>,
    /// The browser shows the starred mods rather than search results.
    favourites_view: bool,
    favourite_results: Arc<Vec<ModInfo>>,
    favourite_missing: Vec<u64>,
    favourite_queued: Vec<u64>,
    /// The starred IDs the shown favourites were fetched for, so a change is noticed without asking again and again.
    favourites_asked: Vec<u64>,
    favourites_loading: Option<Receiver<Result<mods::FavouriteLookup, String>>>,
    /// The words and sort of a search the user started, recorded in the history once it answers.
    history_pending: Option<(String, u32)>,
    /// The words the shown results were searched for, which paging keeps even when the box has been typed in since.
    term_sent: String,
    clearing_history: bool,
    /// The mod whose details window is open.
    details: Option<Arc<ModInfo>>,
    /// The saved collections as read from disk once, until one is saved or deleted.
    collections: Option<Vec<mods::Collection>>,
    /// The collections being read, or read again after one was deleted, off the window's thread.
    collections_loading: Option<mpsc::Receiver<Vec<mods::Collection>>>,
    collections_open: bool,
    /// The name being typed for a new collection, and the mods it will hold.
    saving_collection: Option<(String, Vec<u64>, bool)>,
    /// Download pages waiting for a yes, as there are many.
    opening_pages: Option<Vec<String>>,
    /// What the launch line says about fetching mods, for the settings it was built from, and how many of the
    /// updates ready the next start takes.
    launch: Option<(Arc<Server>, bool)>,
    next_start: Option<(usize, bool)>,
    /// The mods folder being looked through, for the server with this permanent ID.
    finding: Option<DiskSearch>,
    /// Whether a collection with the name typed is saved already, being looked up.
    collection_taken: Option<Receiver<bool>>,
    /// The save-to-folder window is out of the way, and the page shows how it is going.
    download_hidden: bool,
    /// A mod list or install library being read, and the permanent ID it was chosen for.
    importing: Option<(String, Receiver<Result<ModImportPreview, String>>)>,
    /// Incremented whenever `sizes` or `checks` updates, so the filtered installed list cache invalidates cleanly.
    facts_rev: u64,
    /// Cached filtered installed-mod indices keyed on (endpoint, config_edits, facts_rev, show, filter).
    filter_cache: Option<(String, u64, u64, Show, String, Vec<usize>)>,
}

struct DiskSearch {
    endpoint: String,
    folder: String,
    result: Receiver<Result<Vec<u64>, String>>,
}

/// Which servers get this server's mod list, and whether theirs is merged with it or replaced.
struct SyncMods {
    source: String,
    targets: Vec<String>,
    replace: bool,
    /// Replace was clicked once and is waiting for a second click, as it deletes mods.
    sure: bool,
}

impl Default for ModsState {
    fn default() -> Self {
        let (picture_tx, picture_rx) = mpsc::channel();
        Self {
            add_id: String::new(),
            updates_wanted: false,
            query: Query {
                sort: 1,
                per_page: MOD_PAGE_SIZES[0],
                ..Query::default()
            },
            results: Arc::default(),
            searching: None,
            in_flight: None,
            pagination: mods::Pagination::default(),
            categories: Vec::new(),
            loading_categories: None,
            sizes: HashMap::new(),
            sizing: None,
            sizes_for: None,
            error: String::new(),
            favourites_error: String::new(),
            categories_error: String::new(),
            list_filter: String::new(),
            show: Show::All,
            renaming: None,
            categories_tried: None,
            connection: None,
            searched: false,
            pictures: HashMap::new(),
            pictures_asked: HashSet::new(),
            pictures_for: PictureView::None,
            picture_round: Arc::default(),
            server_round: Arc::default(),
            picture_tx,
            picture_rx,
            checks: HashMap::new(),
            checking: None,
            checked_at: None,
            asked: HashSet::new(),
            row_stride: None,
            row_heights: HashMap::new(),
            row_heights_for: None,
            browse_stride: None,
            browse_heights: Vec::new(),
            browse_heights_key: None,
            check_error: String::new(),
            sync: None,
            picking: false,
            picked: HashSet::new(),
            removing_picked: false,
            download_ids: HashMap::new(),
            download: None,
            favourites_view: false,
            favourite_results: Arc::default(),
            favourite_missing: Vec::new(),
            favourite_queued: Vec::new(),
            favourites_asked: Vec::new(),
            favourites_loading: None,
            history_pending: None,
            term_sent: String::new(),
            clearing_history: false,
            details: None,
            collections: None,
            collections_loading: None,
            collections_open: false,
            saving_collection: None,
            opening_pages: None,
            launch: None,
            next_start: None,
            finding: None,
            collection_taken: None,
            download_hidden: false,
            importing: None,
            facts_rev: 0,
            filter_cache: None,
        }
    }
}

impl ModsState {
    /// Text typed for one server shouldn't hide the next server's list.
    pub fn new_server(&mut self) {
        self.list_filter.clear();
        self.show = Show::All;
        self.renaming = None;
        self.sizes_for = None;
        self.sizing = None;
        self.sizes.clear();
        self.launch = None;
        self.next_start = None;
        self.checks.clear();
        self.checking = None;
        self.checked_at = None;
        self.asked.clear();
        self.check_error.clear();
        // Select mode, questions and pop-ups were about the last server's list.
        self.picking = false;
        self.picked.clear();
        self.removing_picked = false;
        self.details = None;
        self.saving_collection = None;
        self.collection_taken = None;
        self.collections_open = false;
        self.collections_loading = None;
        self.opening_pages = None;
        self.clearing_history = false;
        self.facts_rev = self.facts_rev.wrapping_add(1);
        self.filter_cache = None;
        // The last server's installed pictures go once this one's list is drawn.
        self.pictures_for = PictureView::None;
        self.server_round.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether this server's launch options let it fetch mods, worked out once for each copy of its settings, as
    /// the whole launch line is built for it.
    pub(super) fn fetches(&mut self, server: &Arc<Server>) -> bool {
        if !self.launch.as_ref().is_some_and(|(known, _)| Arc::ptr_eq(known, server)) {
            self.launch = Some((server.clone(), crate::launch::fetches_mods(server)));
            self.next_start = None;
        }
        self.fetching()
    }

    /// The same for the server the page is drawn for.
    fn fetching(&self) -> bool {
        self.launch.as_ref().is_some_and(|(_, fetches)| *fetches)
    }

    /// The query for another page of the results on screen: the words that were searched, not the ones typed since.
    fn page_query(&self, page: u32) -> Query {
        Query {
            term: self.term_sent.clone(),
            page,
            ..self.query.clone()
        }
    }

    /// Mods download and go at any time, so sizes are looked at again on the way in.
    pub fn measure_again(&mut self) {
        self.sizes_for = None;
    }

    /// Cached CurseForge name from the latest mod check, if available.
    pub(super) fn cached_mod_name(&self, id: u64) -> Option<&str> {
        self.checks
            .get(&id)
            .and_then(|check| check.name.as_deref())
            .filter(|name| !name.trim().is_empty())
    }

    pub(super) fn begin_disk_search(&mut self, server: &Server) -> Sender<Result<Vec<u64>, String>> {
        let (tx, rx) = mpsc::channel();
        self.finding = Some(DiskSearch {
            endpoint: server.endpoint.clone(),
            folder: server.folder.clone(),
            result: rx,
        });
        tx
    }

    #[cfg(test)]
    pub(super) fn looking_for_test(&self) -> bool {
        self.finding.is_some()
    }

    /// Has the page open its mod update options and show them.
    pub(super) fn show_updates(&mut self) {
        self.updates_wanted = true;
    }

    /// Frees the pictures and results once the Mods page is left, and says whether there was anything to free.
    /// Called every frame off that page, so it's cheap when there's nothing.
    pub fn leave(&mut self) -> bool {
        // Pictures still arriving from a fetch that was running.
        while self.picture_rx.try_recv().is_ok() {}
        // A reply to a search from before would show an old page on return.
        self.searching = None;
        self.in_flight = None;
        self.history_pending = None;
        self.favourites_loading = None;
        self.collection_taken = None;
        self.filter_cache = None;
        self.error.clear();
        self.favourites_error.clear();
        self.favourites_asked.clear();
        self.favourite_missing.clear();
        self.favourite_queued.clear();
        self.searched = false;
        self.query.page = 0;
        self.pagination = mods::Pagination::default();
        if self.pictures_for == PictureView::None && self.results.is_empty() && self.favourite_results.is_empty() {
            return false;
        }
        self.pictures_for = PictureView::None;
        self.picture_round.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.pictures = HashMap::new();
        self.pictures_asked = HashSet::new();
        self.results = Arc::default();
        self.favourite_results = Arc::default();
        self.details = None;
        self.browse_stride = None;
        self.browse_heights = Vec::new();
        self.browse_heights_key = None;
        true
    }
}

/// Says, from a worker, whether another server has been shown since the work began.
fn another_server_since(round: &Arc<std::sync::atomic::AtomicU64>) -> impl Fn() -> bool + Send + 'static {
    let (round, mine) = (Arc::clone(round), round.load(std::sync::atomic::Ordering::Relaxed));
    move || round.load(std::sync::atomic::Ordering::Relaxed) != mine
}

/// The list on the Mods page whose pictures are held.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PictureView {
    None,
    Installed,
    Results,
    Favourites,
}

/// Release off-page textures. Revisiting a page can reuse its disk cache.
fn forget_unshown<T>(pictures: &mut HashMap<u64, T>, asked: &mut HashSet<u64>, shown: &HashSet<u64>) {
    pictures.retain(|id, _| shown.contains(id));
    // Forgotten as asked too, so going back to them fetches them again.
    asked.retain(|id| shown.contains(id));
    pictures.shrink_to_fit();
    asked.shrink_to_fit();
}

impl App {
    /// Frees the pictures of the lists not on screen when another list shows or a new page arrives, and
    /// fetches what the shown one lacks. The installed list asks for its own each frame.
    fn show_pictures(&mut self, server: &Server, ctx: &egui::Context) {
        let view = match (self.tab, self.mods.favourites_view) {
            (0, _) => PictureView::Installed,
            (_, false) => PictureView::Results,
            (_, true) => PictureView::Favourites,
        };
        if view == self.mods.pictures_for {
            return;
        }
        self.mods.pictures_for = view;
        let list = match view {
            PictureView::Results => Arc::clone(&self.mods.results),
            PictureView::Favourites => Arc::clone(&self.mods.favourite_results),
            _ => Arc::default(),
        };
        let mut shown: HashSet<u64> = list.iter().map(|m| m.id).chain(self.mods.details.as_ref().map(|d| d.id)).collect();
        if view == PictureView::Installed {
            shown.extend(&server.mods);
        }
        forget_unshown(&mut self.mods.pictures, &mut self.mods.pictures_asked, &shown);
        self.mods.picture_round.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Still on this page, so no trim: the next frames would fault it all back in.
        self.give_back_later(false);
        // What was on its way is stopped by that, so it is asked for again.
        let pictures = &self.mods.pictures;
        self.mods.pictures_asked.retain(|id| pictures.contains_key(id));
        self.load_pictures(
            list.iter().filter_map(|m| m.logo.as_ref().map(|l| (m.id, l.thumbnail.clone()))),
            ctx,
        );
    }

    /// Fetches the pictures not asked for yet, several at once and from the disk when they were
    /// fetched before, without holding up the window.
    fn load_pictures(&mut self, wanted: impl IntoIterator<Item = (u64, String)>, ctx: &egui::Context) {
        let asked = &mut self.mods.pictures_asked;
        let wanted: Vec<(u64, String)> = wanted
            .into_iter()
            .filter(|(id, url)| url.starts_with("https://") && asked.insert(*id))
            .collect();
        if wanted.is_empty() {
            return;
        }
        let tx = self.mods.picture_tx.clone();
        let ctx = ctx.clone();
        let round = Arc::clone(&self.mods.picture_round);
        let mine = round.load(std::sync::atomic::Ordering::Relaxed);
        let current = move || round.load(std::sync::atomic::Ordering::Relaxed) == mine;
        let still = current.clone();
        // The rest of the queue is skipped, and the workers stop, once their list has gone from the screen.
        let fetch = move |(id, url): (u64, String)| still().then(|| mods::picture(id, &url).map(|p| (id, p))).flatten();
        mods::fetch_in_order(wanted, mods::PICTURE_WORKERS, fetch, move |(id, (width, height, pixels))| {
            let sent = current() && tx.send((id, width, height, pixels)).is_ok();
            // In software drawing, pictures show in batches rather than a frame each.
            ctx.request_repaint_after(no_faster(Duration::ZERO));
            sent
        });
    }

    fn receive_mod_data(&mut self, ctx: &egui::Context) {
        fn received<T>(rx: &Receiver<Result<T, String>>) -> Option<Result<T, String>> {
            match rx.try_recv() {
                Ok(reply) => Some(reply),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("The background task stopped. Try again.".into())),
            }
        }
        let pictures: Vec<_> = self.mods.picture_rx.try_iter().collect();
        // Drop textures when their page goes away.
        for (id, width, height, pixels) in pictures.into_iter().filter(|p| self.mods.pictures_asked.contains(&p.0)) {
            let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &pixels);
            let options = if software() {
                egui::TextureOptions::NEAREST
            } else {
                egui::TextureOptions::LINEAR
            };
            let texture = ctx.load_texture(format!("mod-{id}"), image, options);
            self.mods.pictures.insert(id, texture);
        }
        let state = &mut self.mods;
        if let Some(result) = state.searching.as_ref().and_then(received) {
            state.searching = None;
            state.in_flight = None;
            match result {
                Ok(page) => {
                    let (total, pending) = (page.pagination.total, state.history_pending.take());
                    state.results = Arc::new(page.mods);
                    state.pagination = page.pagination;
                    state.searched = true;
                    state.error.clear();
                    state.pictures_for = PictureView::None;
                    state.browse_heights.clear();
                    state.browse_stride = None;
                    if let Some((term, sort)) = pending {
                        mods::record_search(&mut self.engine.config().mod_searches, &term, sort, total, MOD_SEARCHES_KEPT);
                        self.engine.touched(Instant::now());
                    }
                }
                Err(error) => {
                    // A retry uses the same query. Keep its history entry until it succeeds,
                    // a new search replaces it, or the user leaves the page.
                    // The old page went when the search began, so the page asked for stays the one the buttons count from.
                    state.error = error;
                }
            }
        }
        let state = &mut self.mods;
        if let Some(result) = state.favourites_loading.as_ref().and_then(received) {
            state.favourites_loading = None;
            match result {
                Ok(found) => {
                    state.favourite_results = Arc::new(found.found);
                    state.favourite_missing = found.missing;
                    state.favourite_queued = found.queued;
                    state.favourites_error.clear();
                    state.pictures_for = PictureView::None;
                    state.browse_heights.clear();
                    state.browse_stride = None;
                }
                Err(error) => state.favourites_error = error,
            }
        }
        let state = &mut self.mods;
        if let Some(result) = state.loading_categories.as_ref().and_then(received) {
            state.loading_categories = None;
            match result {
                Ok(list) => state.categories = list,
                Err(error) => state.categories_error = error,
            }
        }
        match state.sizing.as_ref().map(Receiver::try_recv) {
            Some(Ok(sizes)) => {
                state.sizing = None;
                state.sizes = sizes;
                state.facts_rev = state.facts_rev.wrapping_add(1);
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                state.sizing = None;
                // Keep sizes_for so the failure cannot start a thread on every frame.
                self.engine
                    .toast_error("Could not read mod sizes. Reopen Mods to try again.".to_string());
            }
            _ => {}
        }
        if let Some(result) = state.checking.as_ref().and_then(received) {
            state.checking = None;
            match result {
                Ok(checks) => {
                    state.checks = checks;
                    state.next_start = None;
                    state.check_error.clear();
                    state.facts_rev = state.facts_rev.wrapping_add(1);
                }
                Err(error) => {
                    state.check_error = error;
                }
            }
        }
        if state.searching.is_some()
            || state.loading_categories.is_some()
            || state.favourites_loading.is_some()
            || state.checking.is_some()
            || state.sizing.is_some()
        {
            ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(250)));
        }
    }

    fn start_check(&mut self, server: &Server, ctx: &egui::Context) {
        self.mods.asked = server.mods.iter().copied().collect();
        self.mods.checked_at = Some(Instant::now());
        let key = self.engine.config().curseforge_key.clone();
        let (tx, rx) = mpsc::channel();
        let (server, ctx) = (server.clone(), ctx.clone());
        let stopped = another_server_since(&self.mods.server_round);
        std::thread::spawn(move || {
            let _ = tx.send(mods::check(&key, &server, stopped));
            ctx.request_repaint();
        });
        self.mods.checking = Some(rx);
    }

    /// Sample results for `--page mod-updates`, as a picture run never connects to anything.
    pub(super) fn preview_mod_updates(&mut self) {
        self.view = View::Server(0);
        self.page = Page::Mods;
        self.tab = 0;
        let samples = [
            (1, "Sample structures", Freshness::UpdateReady),
            (2, "Sample creatures", Freshness::UpToDate),
            (3, "Sample map", Freshness::NotDownloaded),
            (4, "Removed sample", Freshness::Gone),
        ];
        if let Some(server) = self.engine.config().servers.first_mut() {
            server.mods = samples.iter().map(|(id, ..)| *id).collect();
            server.mod_names = samples.iter().map(|(id, name, _)| (*id, name.to_string())).collect();
        }
        self.mods.checks = samples
            .into_iter()
            .map(|(id, _, freshness)| {
                let facts = if freshness == Freshness::Gone {
                    String::new()
                } else {
                    [
                        "By Sample author",
                        "Updated Mar 04, 2026",
                        "1.5k downloads",
                        "Your copy: Jan 12, 2026",
                    ]
                    .join(FACT_SEPARATOR)
                };
                (
                    id,
                    ModCheck {
                        freshness,
                        restart_eligible: freshness == Freshness::UpdateReady,
                        name: None,
                        facts,
                        summary: "A sample mod.".to_string(),
                        website: None,
                        picture: None,
                    },
                )
            })
            .collect();
    }

    /// Sample search results for `--page mod-browse`, so the browser can be pictured offline.
    pub(super) fn preview_mod_browse(&mut self) {
        self.preview_mod_updates();
        self.tab = 1;
        let sample = |id: u64, name: &str, author: &str, downloads: f64| ModInfo {
            id,
            name: name.to_string(),
            summary: "A sample mod description that runs long enough to wrap onto a second line in a narrow window.".to_string(),
            downloads,
            files: vec![mods::ModFile {
                id,
                name: "sample-windowsserver.zip".to_string(),
                size: 48_000_000,
                date: String::new(),
                versions: Vec::new(),
                download_url: None,
                release_type: 1,
                hashes: Vec::new(),
            }],
            categories: Vec::new(),
            links: mods::ModLinks::default(),
            logo: None,
            created: String::new(),
            main_file: id,
            authors: vec![mods::Author { name: author.to_string() }],
            available: true,
            details: [
                format!("Mod ID {id}"),
                "Categories: Structures".into(),
                "Updated Mar 04, 2026".into(),
            ]
            .join(FACT_GAP),
            line: format!(
                "By {author}{FACT_GAP}{} downloads{FACT_GAP}{}",
                mods::short_count(downloads),
                mods::size_text(48_000_000)
            ),
        };
        self.mods.results = Arc::new(vec![
            sample(1, "Sample structures", "Sample author", 1_500.0),
            sample(5, "Sample quality of life", "Another author", 2_600_000.0),
            sample(6, "Sample creatures plus", "Third author", 84_000.0),
        ]);
        self.mods.categories = vec![
            Category {
                id: 10,
                name: "Structures".to_string(),
            },
            Category {
                id: 11,
                name: "Creatures".to_string(),
            },
        ];
        self.mods.query.categories = vec![10];
        self.mods.pagination = mods::Pagination {
            index: 0,
            shown: 3,
            total: 3,
        };
        self.mods.searched = true;
    }

    fn measure_sizes(&mut self, index: usize, server: &Server, ctx: &egui::Context) {
        // Count one list at a time. Only membership changes affect the space used on disk.
        let mut listed = server.mods.clone();
        listed.sort_unstable();
        let measured = self.mods.sizes_for.as_ref().is_some_and(|(i, list)| *i == index && *list == listed);
        if measured || self.mods.sizing.is_some() {
            return;
        }
        self.mods.sizes_for = Some((index, listed));
        let (tx, rx) = mpsc::channel();
        let (server, ctx) = (server.clone(), ctx.clone());
        let stopped = another_server_since(&self.mods.server_round);
        std::thread::spawn(move || {
            let sizes = mods::installed_sizes(&server, stopped);
            let _ = tx.send(sizes);
            ctx.request_repaint();
        });
        self.mods.sizing = Some(rx);
    }

    /// A newer search replaces one still running, whose result then has nowhere to go.
    fn start_search(&mut self, ctx: &egui::Context) {
        let query = self.mods.query.clone();
        self.search_for(ctx, query);
    }

    fn page_to(&mut self, ctx: &egui::Context, page: u32) {
        self.mods.query.page = page;
        let query = self.mods.page_query(page);
        self.search_for(ctx, query);
    }

    fn search_for(&mut self, ctx: &egui::Context, query: Query) {
        if self.mods.searching.is_some()
            && self.mods.in_flight.as_ref().is_some_and(|pending| {
                pending.term == query.term
                    && pending.sort == query.sort
                    && pending.page == query.page
                    && pending.per_page == query.per_page
                    && pending.categories == query.categories
                    && pending.excluded == query.excluded
            })
        {
            return;
        }
        self.mods.error.clear();
        // Clear the old results before asking, so show_pictures prunes them on the next frame.
        self.mods.results = Arc::default();
        // Its place in those results goes with them, so a failed search can't leave another search's count behind.
        self.mods.pagination = mods::Pagination::default();
        self.mods.pictures_for = PictureView::None;
        let (tx, rx) = mpsc::channel();
        let key = self.engine.config().curseforge_key.clone();
        self.mods.term_sent.clone_from(&query.term);
        let ctx = ctx.clone();
        self.mods.in_flight = Some(query.clone());
        let started = std::thread::Builder::new().name("mod-search".into()).spawn(move || {
            let _ = tx.send(mods::search(&key, &query));
            ctx.request_repaint();
        });
        match started {
            Ok(_) => self.mods.searching = Some(rx),
            Err(error) => {
                self.mods.searching = None;
                self.mods.in_flight = None;
                self.mods.error = format!("Could not start the mod search: {error}");
            }
        }
    }

    fn load_categories(&mut self, ctx: &egui::Context) {
        let key = self.engine.config().curseforge_key.clone();
        // One try per key: a bad key or no internet mustn't turn into a request on every frame.
        if !self.mods.categories.is_empty()
            || self.mods.loading_categories.is_some()
            || self.mods.categories_tried.as_deref() == Some(key.as_str())
        {
            return;
        }
        self.mods.categories_tried = Some(key.clone());
        self.mods.categories_error.clear();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let started = std::thread::Builder::new().name("mod-categories".into()).spawn(move || {
            let _ = tx.send(mods::categories(&key));
            ctx.request_repaint();
        });
        match started {
            Ok(_) => self.mods.loading_categories = Some(rx),
            Err(error) => self.mods.categories_error = format!("Could not load mod categories: {error}"),
        }
    }

    fn add_mod(&mut self, index: usize, id: u64, name: Option<String>) {
        self.edit(index, |s| {
            s.add_mod(id);
            if let Some(name) = name {
                s.mod_names.insert(id, name);
            }
            true
        });
    }

    /// Opens the save box away from the window; the list is written when the choice comes back.
    fn export_mods(&self, ctx: &egui::Context, server: &Server) {
        // A name with a colon or slash in it would make the box refuse the file name.
        let unsafe_in_names = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        let safe: String = server
            .name
            .chars()
            .map(|c| if unsafe_in_names.contains(&c) { '_' } else { c })
            .collect();
        let file = format!("{safe} Mods List.mods");
        let picker: Picker = Box::new(move || {
            super::theme::filtered(super::theme::picker(), &[("Mod list", &["mods"])])
                .set_file_name(file)
                .save_file()
        });
        start_pick(ctx, ("mods-export", server.endpoint.clone()), picker);
    }

    fn save_mod_list(&self, server: &Server, path: std::path::PathBuf) {
        let list = saved_list(server);
        self.write_list(path, move || serde_json::to_vec_pretty(&list).map_err(std::io::Error::from));
    }

    /// Writes a list file off this thread, as it can go to a slow drive.
    fn write_list(&self, path: std::path::PathBuf, make: impl FnOnce() -> std::io::Result<Vec<u8>> + Send + 'static) {
        let engine = self.engine.clone();
        std::thread::spawn(move || {
            let saved = make().and_then(|text| crate::config::atomic_write(&path, &text));
            engine.toast(saved.map_or_else(|e| format!("Could not save the list: {e}"), |()| "Mod list saved".to_string()));
            super::redraw::wake();
        });
    }

    /// Opens the save box for a Markdown list of the server's mods.
    fn export_markdown(&self, ctx: &egui::Context, server: &Server) {
        let file = mods::markdown_file_name(chrono::Local::now());
        let picker: Picker = Box::new(move || {
            super::theme::filtered(super::theme::picker(), &[("Markdown", &["md"])])
                .set_file_name(file)
                .save_file()
        });
        start_pick(ctx, ("mods-markdown", server.endpoint.clone()), picker);
    }

    fn save_markdown(&self, server: &Server, path: std::path::PathBuf) {
        let rows: Vec<mods::MarkdownMod> = server
            .mods
            .iter()
            .map(|id| {
                let check = self.mods.checks.get(id);
                mods::MarkdownMod {
                    id: *id,
                    name: server.mod_name(*id),
                    summary: check.map(|c| c.summary.clone()).unwrap_or_default(),
                    link: mods::page_link(*id, check.and_then(|c| c.website.as_deref())),
                }
            })
            .collect();
        self.write_list(path, move || Ok(mods::markdown_list(&rows, chrono::Local::now()).into_bytes()));
    }

    /// Stars or unstars a mod and saves the choice.
    fn toggle_favourite(&mut self, id: u64) {
        let now = mods::toggle_favourite(&mut self.engine.config().favourite_mods, id);
        self.engine.touched(Instant::now());
        self.engine
            .toast(if now { "Added to favourites" } else { "Removed from favourites" });
    }

    /// Asks CurseForge for the starred mods, without holding up the window.
    fn load_favourites(&mut self, wanted: Vec<u64>, ctx: &egui::Context) {
        self.mods.favourites_error.clear();
        self.mods.favourites_asked.clone_from(&wanted);
        self.mods.favourite_missing.clear();
        self.mods.favourite_queued.clear();
        let key = self.engine.config().curseforge_key.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(mods::lookup(&key, &wanted));
            ctx.request_repaint();
        });
        self.mods.favourites_loading = Some(rx);
    }

    fn import_mods(&self, ctx: &egui::Context, server: &Server) {
        let picker: Picker = Box::new(|| {
            super::theme::filtered(
                super::theme::picker(),
                &[("Mod lists (JSON, CSV table or ID list)", &["mods", "csv", "json"])],
            )
            .pick_file()
        });
        start_pick(ctx, ("mods-import", server.endpoint.clone()), picker);
    }

    fn read_mod_import(&mut self, endpoint: &str, source: ModImportSource) {
        match self.engine.preview_mod_import(endpoint, source) {
            Ok(rx) => self.mods.importing = Some((endpoint.into(), rx)),
            Err(error) => self.engine.toast_only_with(crate::notices::Tone::Bad, error),
        }
    }

    /// Keep the picker result for its own page, without taking over another open confirmation.
    fn receive_mod_import(&mut self, index: usize, endpoint: &str) {
        let Some((target, rx)) = &self.mods.importing else { return };
        if target != endpoint {
            if self.engine.config().find_endpoint(target).is_none() {
                self.mods.importing = None;
            }
            return;
        }
        if self.dialog.is_some() {
            return;
        }
        let read = match rx.try_recv() {
            Ok(read) => read,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Reading the mod import stopped unexpectedly".into()),
        };
        self.mods.importing = None;
        match read {
            Ok(ModImportPreview { list, marks, source }) => {
                self.dialog = Some(Dialog::ImportMods {
                    index,
                    endpoint: endpoint.into(),
                    list,
                    marks,
                    source,
                    with_files: false,
                })
            }
            Err(error) => self.engine.toast_only_with(crate::notices::Tone::Bad, error),
        }
    }

    /// Adds the mods Find mods on disk came back with, to the server it was asked for.
    pub(super) fn receive_found_mods(&mut self) {
        let Some(search) = self.mods.finding.take() else { return };
        let result = match search.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                self.mods.finding = Some(search);
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("Looking for mods on disk stopped unexpectedly".into()),
        };
        let found = match result {
            Ok(found) => found,
            Err(error) => return self.engine.toast_only_with(crate::notices::Tone::Bad, error),
        };
        let list: Vec<(u64, String)> = found.into_iter().map(|id| (id, String::new())).collect();
        if let Err(error) = self.engine.import_mod_list(
            &search.endpoint,
            self.unlocked.as_deref(),
            list,
            Default::default(),
            false,
            Some(search.folder),
        ) {
            self.engine.toast_only_with(crate::notices::Tone::Bad, error);
        }
    }

    /// Takes the mods from another install on this PC, once its folder is chosen.
    fn import_mods_from_folder(&self, ctx: &egui::Context, server: &Server) {
        let picker: Picker = Box::new(|| super::theme::picker().pick_folder());
        start_pick(ctx, ("mods-import-folder", server.endpoint.clone()), picker);
    }

    /// The tools scroll with the list, so in a small window they can't squeeze it down to a line or two.
    fn installed_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| self.installed_list(ui, index, server));
    }

    /// The jobs needed now and then, kept out of the way of the list.
    fn mods_menu(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let locked = self.locked;
        let why = if locked { LOCKED } else { "" };
        if menu_item_if(ui, !locked, "Import list...", why) {
            self.import_mods(ui.ctx(), server);
        }
        if menu_item_if(ui, !locked, "Import from a server folder...", why) {
            if self.on_client() {
                self.client_ask_open(super::client::Ask::ModImport {
                    id: server.endpoint.clone(),
                    folder: String::new(),
                    copy_files: false,
                    browse: false,
                });
            } else {
                self.import_mods_from_folder(ui.ctx(), server);
            }
        }
        if menu_item(ui, "Export list...") {
            self.export_mods(ui.ctx(), server);
        }
        if menu_item_if(ui, !server.mods.is_empty(), "Export as Markdown...", "There are no mods to export") {
            self.export_markdown(ui.ctx(), server);
        }
        if menu_item_if(ui, !server.mods.is_empty(), "Save as collection...", "There are no mods to save") {
            self.mods.saving_collection = Some((String::new(), server.mods.clone(), false));
        }
        if menu_item(ui, "Collections...") {
            self.mods.collections = None;
            self.mods.collections_open = true;
        }
        if !server.mods.is_empty() {
            menu_more(ui, "Copy the list", |ui| {
                for (label, what) in [
                    ("Names", CopyAs::Names),
                    ("IDs", CopyAs::Ids),
                    ("CurseForge links", CopyAs::Links),
                    ("As a table (CSV)", CopyAs::Table),
                ] {
                    if menu_item(ui, label) {
                        let disabled: HashSet<u64> = server.disabled_mods.iter().copied().collect();
                        let passive: HashSet<u64> = server.passive_mods.iter().copied().collect();
                        let dev: HashSet<u64> = server.dev_mods.iter().copied().collect();
                        let rows: Vec<ModRow> = server
                            .mods
                            .iter()
                            .map(|id| {
                                let check = self.mods.checks.get(id);
                                ModRow {
                                    id: *id,
                                    name: server.mod_name(*id),
                                    on: !disabled.contains(id),
                                    passive: passive.contains(id),
                                    dev: dev.contains(id),
                                    updated: check
                                        .and_then(|c| updated_fact(&c.facts))
                                        .map(|u| u.trim_start_matches("Updated ").to_string())
                                        .unwrap_or_default(),
                                    link: mods::page_link(*id, check.and_then(|c| c.website.as_deref())),
                                }
                            })
                            .collect();
                        ui.ctx().copy_text(list_text(&rows, what));
                    }
                }
            });
        }
        if menu_item_if(
            ui,
            !server.mods.is_empty(),
            "Save mod files to a folder...",
            "There are no mods to save",
        ) {
            self.ask_download_folder(ui.ctx(), server, server.mods.clone());
        }
        // A host's mod folders are on the host, so this PC never looks in them.
        let on_host = self.on_client().then(|| format!("Do this on {} itself.", self.client_host()));
        let has_folder = !server.folder.trim().is_empty();
        if menu_item_if(
            ui,
            !locked && has_folder && self.mods.finding.is_none() && on_host.is_none(),
            "Find mods on disk",
            on_host.as_deref().unwrap_or(if locked {
                LOCKED
            } else if !has_folder {
                "Choose an install folder first"
            } else {
                "Looking now"
            }),
        ) {
            // Off this thread, as the folder can be on a slow drive.
            let tx = self.mods.begin_disk_search(server);
            let (server, ctx) = (server.clone(), ui.ctx().clone());
            std::thread::spawn(move || {
                let _ = tx.send(mods::found_on_disk(&server));
                ctx.request_repaint();
            });
        }
        let others: Vec<(usize, String)> = {
            let config = self.engine.config();
            config
                .servers
                .iter()
                .enumerate()
                .filter(|(i, s)| *i != index && !s.mods.is_empty())
                .map(|(i, s)| (i, s.name.clone()))
                .collect()
        };
        if !others.is_empty() && locked {
            menu_item_if(ui, false, "Copy from a server", LOCKED);
        } else if !others.is_empty() {
            menu_more(ui, "Copy from a server", |ui| {
                for (other, name) in &others {
                    if menu_item(ui, name) {
                        if let Some(other) = self.view_of(*other) {
                            self.dialog = Some(Dialog::copy_mods(index, server.endpoint.clone(), Some(other.endpoint.clone())));
                        }
                    }
                }
            });
        }
        let has_others = self.engine.config().servers.len() > 1;
        if menu_item_if(
            ui,
            has_others && !server.mods.is_empty() && !locked,
            "Sync to other servers...",
            if locked {
                LOCKED
            } else if has_others {
                "There are no mods to sync"
            } else {
                "Add another server first"
            },
        ) {
            self.mods.sync = Some(SyncMods {
                source: server.endpoint.clone(),
                targets: Vec::new(),
                replace: false,
                sure: false,
            });
        }
        menu_line(ui);
        let stopped = !locked
            && self
                .engine
                .live()
                .get(index)
                .is_some_and(|l| l.state == crate::engine::State::Stopped);
        let fetches = self.mods.fetching();
        if menu_item_if(
            ui,
            stopped && fetches,
            "Download all again...",
            if !stopped {
                STOP_FIRST
            } else {
                "This server's launch options don't let it fetch mods"
            },
        ) {
            self.dialog = Some(Dialog::ResetMods {
                index,
                endpoint: server.endpoint.clone(),
            });
        }
        if menu_danger(ui, stopped, "Clean up folder...", STOP_FIRST) {
            self.dialog = Some(Dialog::CleanMods(index));
        }
        if menu_danger(
            ui,
            stopped && !server.mods.is_empty(),
            "Remove all...",
            if stopped { "There are no mods to remove" } else { STOP_FIRST },
        ) {
            self.dialog = Some(Dialog::RemoveMods(index));
        }
        if self.on_client() {
            let why = if stopped {
                self.client_why("modDeleteCache")
            } else {
                Some(STOP_FIRST.to_owned())
            };
            if menu_danger(ui, why.is_none(), "Delete cached mod files...", why.as_deref().unwrap_or_default()) {
                let built = super::client::Built::mod_delete_cache(&server.endpoint, &server.name);
                self.client_send(Some(index), built);
            }
        }
    }

    /// Permanent ID of the first other server that has mods, in tab order.
    fn first_mod_source(&self, index: usize) -> Option<String> {
        let config = self.engine.config();
        let endpoint = config.servers.get(index)?.endpoint.as_str();
        config
            .tab_order()
            .into_iter()
            .filter_map(|i| config.servers.get(i))
            .find(|s| s.endpoint != endpoint && !s.endpoint.is_empty() && !s.mods.is_empty())
            .map(|s| s.endpoint.clone())
    }

    /// Adding by ID, the occasional tools and the update check, all in one place at the top.
    fn add_bar(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let locked = self.locked;
        let mod_source = self.first_mod_source(index);
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                // The box gives way so Add, Check for updates and More stay on one line, as far as it can.
                let room = (ui.available_width() - 365.0).clamp(110.0, 220.0);
                let input = ui
                    .add_enabled(
                        !locked,
                        egui::TextEdit::singleline(&mut self.mods.add_id)
                            .hint_text(if room >= 180.0 { "Mod IDs, e.g. 123, 456" } else { "Mod IDs" })
                            .desired_width(room),
                    )
                    .on_hover_text("Separate several IDs with commas");
                let can_add = !locked && !self.mods.add_id.trim().is_empty();
                let enter = can_add && input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let tip = "The ID is on the mod's CurseForge page, under About Project. Separate several with commas.";
                if icon_button_if(ui, can_add, icon::ADD, "Add mod", Look::Primary)
                    .on_disabled_hover_text(if locked { LOCKED } else { tip })
                    .on_hover_text(tip)
                    .clicked()
                    || enter
                {
                    match parse_ids(&self.mods.add_id) {
                        Some(ids) => {
                            let (old, new): (Vec<u64>, Vec<u64>) = ids.into_iter().partition(|id| server.mods.contains(id));
                            if !new.is_empty() {
                                // Pasting a collection should mark the configuration changed only once.
                                self.edit(index, |server| {
                                    for &id in &new {
                                        server.add_mod(id);
                                    }
                                    true
                                });
                                let next = if self.mods.fetching() {
                                    "Downloads start the next time the server starts."
                                } else {
                                    "Automatic mod downloads are off in Launch options."
                                };
                                self.engine.toast(format!("Added {}. {next}", plural(new.len(), "mod")));
                            }
                            if !old.is_empty() {
                                let list: Vec<String> = old.iter().take(4).map(u64::to_string).collect();
                                let more = if old.len() > list.len() {
                                    format!(" and {} more", old.len() - list.len())
                                } else {
                                    String::new()
                                };
                                self.engine.toast(format!("Already on this server: {}{more}", list.join(", ")));
                            }
                            self.mods.add_id.clear();
                        }
                        None => self
                            .engine
                            .toast("Mod IDs are positive numbers, separated by commas. You'll find them on each mod's CurseForge page."),
                    }
                }
                if enter {
                    input.request_focus();
                }
                if !server.mods.is_empty() {
                    let checking = self.mods.checking.is_some();
                    let checked = Some(format!(
                        "Refreshes every mod's name and last updated date. CFWidget can fill in if the default connection fails.{}",
                        self.mods
                            .checked_at
                            .map_or(String::new(), |at| format!(" Last checked {}.", ago(at.elapsed().as_secs())))
                    ));
                    let button = if checking {
                        ui.add_enabled(false, egui::Button::new("Checking..."))
                            .on_disabled_hover_text("Already checking")
                    } else {
                        icon_button(ui, icon::REFRESH, "Check for updates", Look::Plain)
                    };
                    if checked.map_or(button.clone(), |text| button.on_hover_text(text)).clicked() {
                        self.start_check(server, ui.ctx());
                    }
                    if checking {
                        super::theme::busy(ui);
                    }
                }
                if let Some(source) = mod_source {
                    if ui
                        .add_enabled(!locked, egui::Button::new("Copy from server..."))
                        .on_hover_text("Copy mods from another server onto this server")
                        .on_disabled_hover_text(LOCKED)
                        .clicked()
                    {
                        self.dialog = Some(Dialog::copy_mods(index, server.endpoint.clone(), Some(source)));
                    }
                }
                MenuButton::new("More")
                    .config(menu_config())
                    .ui(ui, |ui| self.mods_menu(ui, index, server));
            });
            let fetches = self.mods.fetching();
            let enabled = [
                server.reset_mods_on_restart,
                server.restart_on_mod_update,
                server.clean_mods_on_start,
                server.hold_empty_mods,
            ]
            .into_iter()
            .filter(|on| *on)
            .count();
            let label = if enabled == 0 {
                "Mod updates and startup".to_string()
            } else {
                format!("Mod updates and startup ({enabled} on)")
            };
            let wanted = std::mem::take(&mut self.mods.updates_wanted);
            let shown = egui::CollapsingHeader::new(label)
                .id_salt(("mod-startup-options", &server.endpoint))
                .default_open(enabled > 0)
                .open(wanted.then_some(true))
                .show(ui, |ui| self.mod_startup_options(ui, index, server, fetches));
            if wanted {
                shown.header_response.request_focus();
                shown.header_response.scroll_to_me(Some(egui::Align::TOP));
            }
        });
    }

    pub(super) fn mod_startup_options(&mut self, ui: &mut Ui, index: usize, server: &Server, fetches: bool) {
        let locked = self.locked || self.settings_locked(index);
        let hold_why = self.client_why_for("holdEmptyMods", &server.endpoint);
        if hold_why.is_none() {
            let mut hold = server.hold_empty_mods;
            if ui
                .add_enabled_ui(!locked, |ui| {
                    tick(ui, &mut hold, "Hold starts and restarts if all active mods disappear")
                })
                .inner
                .changed()
            {
                self.edit(index, |s| {
                    if s.endpoint != server.endpoint {
                        return false;
                    }
                    s.hold_empty_mods = hold;
                    true
                });
            }
            ui.label(RichText::new("Uses the last normal game-ready start on this map. Until then, no starts are held. Turn this off to approve an intentionally empty list.").small().color(MUTED));
        } else if let Some(why) = hold_why {
            let text = format!("Holding starts when all active mods disappear isn't available now. {why}");
            ui.label(RichText::new(text).small().color(MUTED));
        }
        let mut reset = server.reset_mods_on_restart;
        let shown = ui
            .add_enabled_ui(!locked && (fetches || reset), |ui| {
                tick(ui, &mut reset, "Download mods fresh on every scheduled restart")
            })
            .inner;
        if shown.changed() {
            self.edit(index, |s| {
                if s.endpoint != server.endpoint {
                    return false;
                }
                s.reset_mods_on_restart = reset;
                true
            });
        }
        if !fetches {
            shown.on_disabled_hover_text("Turn on mod downloads in Launch options first.");
        }
        let mut restart = server.restart_on_mod_update;
        let available = self.mod_checks_available();
        if available.is_none() {
            ui.label(RichText::new("Waiting for the host's mod check settings.").color(MUTED));
        } else if available == Some(false) {
            ui.label(
                RichText::new("Automatic mod checks are paused. Add a CurseForge API key under Mod search in App settings.").color(MUTED),
            );
            if ui.link("Open Mod search").clicked() {
                self.open_general_section(ui.ctx(), "Mod search");
            }
        }
        let shown = ui
            .add_enabled_ui(!locked && ((fetches && available == Some(true)) || restart), |ui| {
                tick(ui, &mut restart, "Restart when a mod updates")
            })
            .inner;
        let changed = shown.changed();
        if !fetches {
            shown.on_disabled_hover_text("Turn on mod downloads in Launch options first.");
        }
        if changed {
            self.edit(index, |s| {
                if s.endpoint != server.endpoint {
                    return false;
                }
                s.restart_on_mod_update = restart;
                true
            });
        }
        let mut clean = server.clean_mods_on_start;
        // Cleared files only come back when the game downloads them, so it can't be turned on without that. Turning it off always works.
        let shown = ui
            .add_enabled_ui(!locked && (fetches || clean), |ui| {
                tick(ui, &mut clean, "Clear mod files before every start")
                    .on_hover_text("Deletes this server’s downloaded mods before each start. Fetching fresh copies takes longer.")
            })
            .inner;
        let changed = shown.changed();
        if !fetches {
            shown.on_disabled_hover_text("Turn on mod downloads in Launch options first.");
        }
        if changed {
            self.edit(index, |s| {
                if s.endpoint != server.endpoint {
                    return false;
                }
                s.clean_mods_on_start = clean;
                true
            });
        }
    }

    fn installed_header(&mut self, ui: &mut Ui, index: usize, server: &Server, total: u64, updates: usize, off: usize) -> bool {
        // Counts live on the filter chips below and the tab title, so no separate summary strip repeats them.
        let known = !self.mods.checks.is_empty();
        if updates > 0 {
            let (eligible, fetches) = match self.mods.next_start {
                Some(known) => known,
                None => *self.mods.next_start.insert(next_start_updates(server, &self.mods.checks)),
            };
            banner(ui, WARN, &mods::updates_text(updates, eligible, fetches), None);
        }
        if !self.mods.check_error.is_empty() {
            banner(ui, BAD, &format!("Couldn't check for mod updates: {}", self.mods.check_error), None);
        }
        for (platform, limit, name) in [("PS5", PLAYSTATION_LIMIT, "PlayStation"), ("XSX", XBOX_LIMIT, "Xbox")] {
            if server.platforms.iter().any(|p| p == platform) && total > limit {
                banner(
                    ui,
                    WARN,
                    &format!("{name} players can only load {} of mods.", mods::size_text(limit)),
                    None,
                );
            }
        }
        if server.mods.is_empty() {
            self.no_mods_card(ui, index, server);
            return false;
        }
        let filtering = server.mods.len() > 1 || !self.mods.list_filter.is_empty() || self.mods.show != Show::All;
        // Wraps in a small window: a row that overflows widens the whole page after it.
        ui.horizontal_wrapped(|ui| {
            if filtering {
                ui.add(
                    search_field(&mut self.mods.list_filter)
                        .hint_text("Find by name or ID")
                        .desired_width(200.0),
                );
                let ready = if known { updates.to_string() } else { "-".to_string() };
                for (show, name, count) in [
                    (Show::All, "All", server.mods.len().to_string()),
                    (Show::On, "On", (server.mods.len() - off).to_string()),
                    (Show::Off, "Off", off.to_string()),
                    (Show::Updates, "Updates", ready),
                ] {
                    if chip(ui, self.mods.show == show, &format!("{name}  {count}")) {
                        self.mods.show = show;
                    }
                }
                if chip(ui, self.mods.picking, "Select") {
                    self.mods.picking = !self.mods.picking;
                    self.mods.picked.clear();
                }
                if (!self.mods.list_filter.is_empty() || self.mods.show != Show::All) && ui.button("Clear filters").clicked() {
                    self.mods.list_filter.clear();
                    self.mods.show = Show::All;
                }
            }
            // Nothing to report until a mod is downloaded; "0 B" only looks like a fault.
            if total > 0 {
                // Kept whole, so a narrow window moves it to the next line rather than splitting it.
                ui.add(egui::Label::new(RichText::new(format!("{} on disk", mods::size_text(total))).color(MUTED)).extend())
                    .on_hover_text("Space the downloaded mods take on this PC");
            }
        });
        ui.add_space(4.0);
        true
    }

    fn installed_list(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let locked = self.locked;
        self.keep_mod_facts(index, server, ui.ctx());
        self.add_bar(ui, index, server);
        let total: u64 = self.mods.sizes.values().sum();
        // Looked up once per mod on every frame, so as sets rather than walking Vecs each time.
        let disabled: HashSet<u64> = server.disabled_mods.iter().copied().collect();
        let passive_set: HashSet<u64> = server.passive_mods.iter().copied().collect();
        let dev_set: HashSet<u64> = server.dev_mods.iter().copied().collect();
        let is_ready = |checks: &HashMap<u64, ModCheck>, id: &u64| {
            !disabled.contains(id) && checks.get(id).is_some_and(|c| c.freshness == Freshness::UpdateReady)
        };
        let updates = server.mods.iter().filter(|id| is_ready(&self.mods.checks, id)).count();
        let off = server.mods.iter().filter(|id| disabled.contains(id)).count();
        if !self.installed_header(ui, index, server, total, updates, off) {
            return;
        }
        let dev_allowed = self.engine.config().allow_mod_dev;
        let mut change: Option<ServerChange> = None;
        let filter = self.mods.list_filter.trim().to_lowercase();
        let show = self.mods.show;
        let edits = crate::hang::config_edits();
        let facts_rev = self.mods.facts_rev;
        let visible = if let Some((ep, ce, fr, sh, fl, cached)) = &self.mods.filter_cache {
            if *ep == server.endpoint && *ce == edits && *fr == facts_rev && *sh == show && *fl == filter {
                cached.clone()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let cache_hit = self.mods.filter_cache.as_ref().is_some_and(|(ep, ce, fr, sh, fl, _)| {
            *ep == server.endpoint && *ce == edits && *fr == facts_rev && *sh == show && *fl == filter
        });
        let visible = if cache_hit {
            visible
        } else {
            let matches = |id: u64| {
                let wanted = match show {
                    Show::All => true,
                    Show::On => !disabled.contains(&id),
                    Show::Off => disabled.contains(&id),
                    Show::Updates => is_ready(&self.mods.checks, &id),
                };
                // Format the size only when the name and ID didn't match.
                let size = || {
                    self.mods
                        .sizes
                        .get(&id)
                        .filter(|s| **s > 0)
                        .is_some_and(|s| mods::size_text(*s).to_lowercase().contains(&filter))
                };
                wanted
                    && (filter.is_empty()
                        || server.mod_name(id).to_lowercase().contains(&filter)
                        || id.to_string().contains(&filter)
                        || size())
            };
            let computed: Vec<usize> = (0..server.mods.len()).filter(|position| matches(server.mods[*position])).collect();
            self.mods.filter_cache = Some((server.endpoint.clone(), edits, facts_rev, show, filter, computed.clone()));
            computed
        };
        let mut bulk: Option<mods::Bulk> = None;
        if self.mods.picking {
            self.picking_bar(ui, server, &visible, &mut bulk);
        }
        let mut pick_change: Option<(u64, bool)> = None;
        let checking = self.mods.checking.is_some();
        let picking = self.mods.picking;
        let mut renaming = self.mods.renaming.take();
        let mut named: Option<(u64, String)> = None;
        // Defer removals until confirmed.
        let mut ask_remove: Option<(u64, String)> = None;
        // Only the rows on screen are laid out; the others just take their room: the height each had when it was
        // last drawn, or the last drawn row's for one not seen yet, so a taller row doesn't skew the scrolling.
        let clip = ui.clip_rect();
        let mut stride = self.mods.row_stride;
        // Measures of mods no longer in the list go whenever the list changes, whatever its length.
        let list = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            server.mods.hash(&mut hasher);
            hasher.finish()
        };
        if self.mods.row_heights_for != Some(list) {
            let kept: HashSet<u64> = server.mods.iter().copied().collect();
            self.mods.row_heights.retain(|id, _| kept.contains(id));
            self.mods.row_heights_for = Some(list);
        }
        let (mut first_drawn, mut last_drawn) = (None::<usize>, None::<usize>);
        for (row, &position) in visible.iter().enumerate() {
            let id = server.mods[position];
            let top = ui.cursor().top();
            let editing = renaming.as_ref().is_some_and(|(r, _)| *r == id);
            if let Some(height) = self.mods.row_heights.get(&id).copied().or(stride).filter(|_| !editing) {
                if top + height < clip.top() || top > clip.bottom() {
                    ui.allocate_space(egui::Vec2::new(
                        ui.available_width(),
                        (height - ui.spacing().item_spacing.y).max(0.0),
                    ));
                    continue;
                }
            }
            first_drawn.get_or_insert(row);
            last_drawn = Some(row);
            // While filtered these are the neighbours on screen, so a click always shows a move.
            let above = row.checked_sub(1).map(|r| visible[r]);
            let below = visible.get(row + 1).copied();
            let on = !disabled.contains(&id);
            let passive = passive_set.contains(&id);
            let name = server.mod_name(id);
            let check = self.mods.checks.get(&id);
            let url = check
                .and_then(|check| check.website.as_deref())
                .filter(|u| mods::curseforge_page(u));
            let row_menu_for = ModMenu {
                id,
                name: &name,
                url,
                passive,
                first: position == 0,
                last: position + 1 == server.mods.len(),
                locked,
            };
            let mut picked = ModMenuPick::default();
            // Key each virtualized row by mod ID so switches, ticks and context menus stay bound when scrolling.
            let row_id = ui.make_persistent_id(("installed-mod", id));
            ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                row_frame(ui, !on, |ui| {
                    // A set height: a plain layout here would stretch each row to the bottom of the page.
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(ui.available_width(), 44.0),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            // Only the controls that change the server are turned off, so the row still scrolls and opens.
                            ui.add_enabled_ui(!locked, |ui| {
                                if remove_button(ui, id) {
                                    change = Some(Box::new(move |s| s.remove_mod(id)));
                                }
                                if ui
                                    .add_enabled(below.is_some(), egui::Button::new("Down"))
                                    .on_hover_text("Load later")
                                    .on_disabled_hover_text("Already last in the list")
                                    .clicked()
                                {
                                    let other = server.mods[below.unwrap_or(position)];
                                    change = Some(Box::new(move |s| swap_mods(&mut s.mods, id, other)));
                                }
                                if ui
                                    .add_enabled(above.is_some(), egui::Button::new("Up"))
                                    .on_hover_text("Load sooner")
                                    .on_disabled_hover_text("Already first in the list")
                                    .clicked()
                                {
                                    let other = server.mods[above.unwrap_or(position)];
                                    change = Some(Box::new(move |s| swap_mods(&mut s.mods, id, other)));
                                }
                                let mut turned = on;
                                if switch(ui, &mut turned, "Mod on")
                                    .on_hover_text("Turn this mod on or off without removing it")
                                    .changed()
                                {
                                    change = Some(Box::new(move |s| Server::set_mod_flag(&s.mods, &mut s.disabled_mods, id, !turned)));
                                }
                                if dev_allowed {
                                    let mut dev = dev_set.contains(&id);
                                    if tick(ui, &mut dev, "Dev mode").changed() {
                                        change = Some(Box::new(move |s| Server::set_mod_flag(&s.mods, &mut s.dev_mods, id, dev)));
                                    }
                                }
                            });
                            row_menu(ui, id, &name, |ui| mod_row_menu(ui, &row_menu_for, &mut picked));
                            // What's left of the row, so a long name is cut short instead of running under the buttons.
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                if picking {
                                    let mut ticked = self.mods.picked.contains(&id);
                                    let pick = tick(ui, &mut ticked, "").on_hover_text("Pick this mod");
                                    pick.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::accesskit::Role::CheckBox,
                                            ui.is_enabled(),
                                            ticked,
                                            format!("Pick {name}"),
                                        )
                                    });
                                    if pick.changed() {
                                        pick_change = Some((id, ticked));
                                    }
                                }
                                ui.add_sized(
                                    [26.0, 40.0],
                                    egui::Label::new(RichText::new((position + 1).to_string()).monospace().color(MUTED)),
                                );
                                mod_picture(ui, self.mods.pictures.get(&id), &name, 40.0, on);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    let colour = if on { TEXT } else { MUTED };
                                    let box_id = ui.make_persistent_id(("rename-mod", id));
                                    if let Some((_, text)) = renaming.as_mut().filter(|(r, _)| *r == id) {
                                        let edit = ui.add(
                                            egui::TextEdit::singleline(text)
                                                .id(box_id)
                                                .hint_text("Blank goes back to the CurseForge name")
                                                .desired_width(ui.available_width().min(360.0)),
                                        );
                                        if edit.lost_focus() {
                                            let keep = !ui.input(|i| i.key_pressed(egui::Key::Escape));
                                            named = keep.then(|| (id, text.trim().to_string()));
                                            renaming = None;
                                        }
                                        return;
                                    }
                                    let title = ui.add(
                                        egui::Label::new(RichText::new(&name).strong().color(colour))
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                    );
                                    picked.rename |= title.double_clicked() && !locked;
                                    context_menu(&title, |ui| mod_row_menu(ui, &row_menu_for, &mut picked));
                                    title.on_hover_text("Double-click to rename. Right-click for more.");
                                    if picked.rename {
                                        renaming = Some((id, name.clone()));
                                        ui.memory_mut(|m| m.request_focus(box_id));
                                    }
                                    ui.horizontal(|ui| {
                                        if !on {
                                            pill(ui, "Off", MUTED);
                                        }
                                        if passive {
                                            pill(ui, "Passive", MUTED);
                                        }
                                        match check {
                                            Some(check) => {
                                                let (state, colour) = freshness_text(&check.freshness);
                                                pill(ui, state, colour);
                                            }
                                            None if checking => pill(ui, "Checking...", MUTED),
                                            None => {}
                                        }
                                        let mut facts = format!("ID {id}");
                                        if let Some(size) = self.mods.sizes.get(&id).filter(|s| **s > 0) {
                                            facts.push_str(&format!("{FACT_GAP}{}", mods::size_text(*size)));
                                        }
                                        // The row keeps to what fits; everything else CurseForge said is on hover.
                                        if let Some(updated) = check.and_then(|c| updated_fact(&c.facts)) {
                                            facts.push_str(FACT_GAP);
                                            facts.push_str(updated);
                                        }
                                        let line = ui.add(egui::Label::new(RichText::new(facts).color(MUTED)).truncate());
                                        // Built only while hovered, as every row is drawn on every frame.
                                        if let Some(check) = check.filter(|c| !c.facts.is_empty() || !c.summary.is_empty()) {
                                            line.on_hover_ui(|ui| {
                                                for fact in check
                                                    .facts
                                                    .split(FACT_SEPARATOR)
                                                    .chain([check.summary.as_str()])
                                                    .filter(|s| !s.is_empty())
                                                {
                                                    ui.label(fact);
                                                }
                                            });
                                        }
                                    });
                                });
                            });
                        },
                    );
                });
            });
            if picked.change.is_some() {
                change = picked.change;
            }
            if picked.remove {
                ask_remove = Some((id, name.clone()));
            }
            let height = ui.cursor().top() - top;
            self.mods.row_heights.insert(id, height);
            stride = Some(height);
        }
        self.mods.row_stride = stride;
        // Request thumbnails only for visible rows (+ small overscan) and bound GPU texture memory on huge lists.
        if let (Some(first), Some(last)) = (first_drawn, last_drawn) {
            let start = first.saturating_sub(12);
            let end = (last + 13).min(visible.len());
            let wanted: Vec<(u64, String)> = visible[start..end]
                .iter()
                .map(|&pos| server.mods[pos])
                .filter(|id| !self.mods.pictures_asked.contains(id))
                .filter_map(|id| Some((id, self.mods.checks.get(&id)?.picture.clone()?)))
                .collect();
            if !wanted.is_empty() {
                self.load_pictures(wanted, ui.ctx());
            }
            if self.mods.pictures.len() > 200 {
                let keep_start = first.saturating_sub(60);
                let keep_end = (last + 61).min(visible.len());
                let mut keep: HashSet<u64> = visible[keep_start..keep_end].iter().map(|&pos| server.mods[pos]).collect();
                if let Some(details) = &self.mods.details {
                    keep.insert(details.id);
                }
                forget_unshown(&mut self.mods.pictures, &mut self.mods.pictures_asked, &keep);
            }
        }
        if visible.is_empty() {
            let note = match show {
                Show::Updates if checking => "Checking for updates…",
                Show::Updates if self.mods.checks.is_empty() => "Choose Check for updates to see which mods can be updated.",
                Show::Updates if updates == 0 && self.mods.check_error.is_empty() => "No updates found for enabled mods.",
                Show::Off if off == 0 => "All mods are on.",
                Show::On if off == server.mods.len() => "All mods are off.",
                _ => "No mods match. Try a different name or clear the filters.",
            };
            ui.colored_label(MUTED, note);
            if looks_like_plugin_query(&self.mods.list_filter) {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Looking for ArkAPI server plugins?").small().color(MUTED));
                    if ui.link("Open Server plugins").clicked() {
                        self.open_page(Page::ServerApi);
                    }
                });
            }
        }
        if let Some((id, ticked)) = pick_change {
            if ticked {
                self.mods.picked.insert(id);
            } else {
                self.mods.picked.remove(&id);
            }
        }
        if let Some(what) = bulk {
            let ids: Vec<u64> = self.mods.picked.iter().copied().collect();
            let mut count = 0;
            self.edit(index, |s| {
                if s.endpoint != server.endpoint {
                    return false;
                }
                count = mods::apply_bulk(s, &ids, what);
                true
            });
            self.engine.toast(bulk_text(what, count));
        }
        self.mods.renaming = renaming;
        if let Some((id, name)) = ask_remove {
            self.dialog = Some(Dialog::RemoveMod { index, id, name });
        }
        if let Some((id, name)) = named {
            self.name_mod(index, &server.endpoint, id, name);
        }
        if let Some(apply) = change {
            self.edit(index, |s| {
                if s.endpoint != server.endpoint {
                    return false;
                }
                apply(s);
                true
            });
        }
    }

    /// Keeps the sizes, the update check and the names of the mods up to date.
    fn keep_mod_facts(&mut self, index: usize, server: &Server, ctx: &egui::Context) {
        // On a remote host, the server's mod folder lives on the host; never read this PC's disk or auto-create remote drafts.
        if self.on_client() {
            return;
        }
        self.measure_sizes(index, server, ctx);
        let can_check = !server.mods.is_empty();
        let due =
            self.mods.checked_at.is_none_or(|at| at.elapsed() >= CHECK_AGAIN) || server.mods.iter().any(|id| !self.mods.asked.contains(id));
        if can_check && due && self.mods.checking.is_none() && self.screenshot.is_none() {
            self.start_check(server, ctx);
        }
        // Replace placeholders for imported IDs while preserving names set by the user.
        let renamed: Vec<(u64, String)> = server
            .mods
            .iter()
            .filter_map(|id| {
                let name = self.mods.checks.get(id)?.name.as_ref()?;
                (!stand_in(Some(name)) && stand_in(server.mod_names.get(id))).then(|| (*id, name.clone()))
            })
            .collect();
        if !renamed.is_empty() {
            self.edit(index, |s| fill_mod_names(s, &server.endpoint, renamed));
        }
    }

    fn no_mods_card(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let mod_source = self.first_mod_source(index);
        let locked = self.locked;
        card(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(12.0);
                let roomy = ui.available_width() >= 480.0 && ui.clip_rect().bottom() - ui.cursor().top() >= 274.0;
                if let Some(id) = roomy.then(|| Art::Mods.texture(ui.ctx())).flatten() {
                    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(80.0), egui::Sense::hover());
                    super::illustrations::paint(ui, rect, id);
                } else {
                    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(scale::GLYPH), egui::Sense::hover());
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        icon::MODS,
                        egui::FontId::proportional(scale::GLYPH),
                        MUTED,
                    );
                }
                card_title(ui, "No mods on this server yet");
                let help = if self.mods.fetching() {
                    "Browse CurseForge or paste IDs above. Mods download when the server starts."
                } else {
                    "Browse CurseForge or paste IDs above to build your mod list."
                };
                ui.colored_label(MUTED, help);
                ui.add_space(6.0);
                if icon_button(ui, icon::MODS, "Browse CurseForge", Look::Primary).clicked() {
                    self.tab = 1;
                }
                if let Some(source) = mod_source {
                    ui.add_space(4.0);
                    if icon_button_if(ui, !locked, icon::COPY, "Copy from another server...", Look::Plain)
                        .on_hover_text("Copy mods from an existing server onto this server")
                        .on_disabled_hover_text(LOCKED)
                        .clicked()
                    {
                        self.dialog = Some(Dialog::copy_mods(index, server.endpoint.clone(), Some(source)));
                    }
                }
                ui.add_space(12.0);
            });
        });
    }

    /// Takes a name typed for a mod.
    fn name_mod(&mut self, index: usize, endpoint: &str, id: u64, name: String) {
        // Blank drops the typed name, so CurseForge's comes back on the next check.
        let found = self.mods.checks.get(&id).and_then(|c| c.name.clone());
        self.edit(index, |s| {
            if s.endpoint != endpoint || !s.mods.contains(&id) {
                return false;
            }
            match (name.is_empty(), found) {
                (false, _) => s.mod_names.insert(id, name),
                (true, Some(found)) => s.mod_names.insert(id, found),
                (true, None) => s.mod_names.remove(&id),
            };
            true
        });
    }

    fn search_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let mut search = false;
        let mut open_plugins = false;
        let (compact, has_history, starred) = {
            let config = self.engine.config();
            (config.mod_compact, !config.mod_searches.is_empty(), config.favourite_mods.len())
        };
        card(ui, |ui| {
            let compact_bar = ui.available_width() < 760.0;
            let filters_id = ui.make_persistent_id("browse-filters-open");
            let mut filters_open = !compact_bar || ui.data(|d| d.get_temp::<bool>(filters_id)).unwrap_or(false);
            let chosen_count = self.mods.query.categories.len() + self.mods.query.excluded.len();
            // Keep the search row single-line on compact windows by collapsing secondary filters behind a toggle.
            let search_width = if compact_bar {
                (ui.available_width() - 320.0).clamp(130.0, 260.0)
            } else {
                (ui.available_width() - 414.0).clamp(140.0, 300.0)
            };
            ui.horizontal_wrapped(|ui| {
                let input = ui.add(
                    search_field(&mut self.mods.query.term)
                        .hint_text(if search_width < 270.0 {
                            "Search mods"
                        } else {
                            "Search ARK: Survival Ascended mods"
                        })
                        .char_limit(100)
                        .desired_width(search_width),
                );
                search |= input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                search |= primary(ui, "Search").clicked();
                if compact_bar {
                    let label = if chosen_count == 0 {
                        "Filters".to_string()
                    } else {
                        format!("Filters ({chosen_count})")
                    };
                    if chip(ui, filters_open, &label) {
                        filters_open = !filters_open;
                        ui.data_mut(|d| d.insert_temp(filters_id, filters_open));
                    }
                    if named_chip(
                        ui,
                        self.mods.favourites_view,
                        &format!("{}  Favourites  {starred}", icon::STARRED),
                        &format!("Favourites {starred}"),
                    ) {
                        self.mods.favourites_view = !self.mods.favourites_view;
                        self.mods.favourites_loading = None;
                        self.mods.favourites_asked.clear();
                        self.mods.favourite_results = Arc::default();
                        self.mods.favourite_missing.clear();
                        self.mods.favourite_queued.clear();
                        self.mods.favourites_error.clear();
                    }
                } else {
                    // Each clears the words and starts again at the first page.
                    for (label, sort) in mods::QUICK_PICKS {
                        let on = !self.mods.favourites_view
                            && (self.mods.searched || self.mods.searching.is_some())
                            && self.mods.term_sent.trim().is_empty()
                            && self.mods.query.sort == sort;
                        if chip(ui, on, label) {
                            self.mods.query.term.clear();
                            self.mods.query.sort = sort;
                            search = true;
                        }
                    }
                }
                if !self.mods.favourites_view && self.mods.searching.is_some() {
                    super::theme::busy(ui);
                }
            });
            if filters_open {
                if compact_bar {
                    ui.horizontal_wrapped(|ui| {
                        for (label, sort) in mods::QUICK_PICKS {
                            let on = !self.mods.favourites_view
                                && (self.mods.searched || self.mods.searching.is_some())
                                && self.mods.term_sent.trim().is_empty()
                                && self.mods.query.sort == sort;
                            if chip(ui, on, label) {
                                self.mods.query.term.clear();
                                self.mods.query.sort = sort;
                                search = true;
                            }
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Sort by").color(MUTED));
                    let sort = SORTS
                        .iter()
                        .find(|(id, _)| *id == self.mods.query.sort)
                        .map_or("Sort", |(_, name)| name);
                    egui::ComboBox::from_id_salt("sort")
                        .selected_text(sort)
                        .width(140.0)
                        .show_ui(ui, |ui| {
                            for (id, name) in SORTS {
                                search |= ui.selectable_value(&mut self.mods.query.sort, id, name).changed();
                            }
                        });
                    let title = if chosen_count == 0 {
                        "All categories".to_string()
                    } else {
                        format!("Categories ({chosen_count})")
                    };
                    // Stays open, as a category takes two clicks to leave out.
                    MenuButton::new(title).config(menu_config()).ui(ui, |ui| {
                        ui.label(RichText::new("Click once to include, twice to leave out, three times to clear.").color(MUTED));
                        let categories = &self.mods.categories;
                        if categories.is_empty() {
                            let text = if self.mods.loading_categories.is_some() {
                                "Loading categories..."
                            } else if !self.mods.categories_error.is_empty() {
                                &self.mods.categories_error
                            } else {
                                "No categories loaded. Check your connection and try Search again."
                            };
                            ui.label(RichText::new(text).color(MUTED));
                            if !self.mods.categories_error.is_empty() && ui.button("Retry categories").clicked() {
                                self.mods.categories_tried = None;
                            }
                        }
                        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                            for c in categories {
                                let query = &mut self.mods.query;
                                let (include, exclude) = (query.categories.contains(&c.id), query.excluded.contains(&c.id));
                                let text = match (include, exclude) {
                                    (true, _) => RichText::new(format!("{}  {}", icon::CHECK, c.name)).color(GOOD),
                                    (_, true) => RichText::new(format!("{}  {}", icon::CLOSE, c.name)).color(BAD),
                                    _ => RichText::new(c.name.as_str()),
                                };
                                let button = ui.button(text);
                                let button = if include {
                                    spoken(button, &format!("{}, included", c.name))
                                } else if exclude {
                                    spoken(button, &format!("{}, excluded", c.name))
                                } else {
                                    button
                                };
                                if button.clicked() {
                                    query.categories.retain(|i| *i != c.id);
                                    query.excluded.retain(|i| *i != c.id);
                                    if !include && !exclude {
                                        query.categories.push(c.id);
                                    } else if include {
                                        query.excluded.push(c.id);
                                    }
                                    search = true;
                                }
                            }
                        });
                    });
                    let mut size = self.mods.query.per_page;
                    egui::ComboBox::from_id_salt("per-page")
                        .selected_text(format!("{size} per page"))
                        .width(110.0)
                        .show_ui(ui, |ui| {
                            for choice in MOD_PAGE_SIZES {
                                ui.selectable_value(&mut size, choice, format!("{choice} per page"));
                            }
                        });
                    if size != self.mods.query.per_page {
                        self.mods.query.per_page = size;
                        self.engine.config().mod_page_size = size;
                        self.engine.touched(Instant::now());
                        search = true;
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(130.0, BUTTON_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if chip(ui, !compact, "Cards") && compact {
                                self.engine.config().mod_compact = false;
                                self.engine.touched(Instant::now());
                            }
                            if chip(ui, compact, "List") && !compact {
                                self.engine.config().mod_compact = true;
                                self.engine.touched(Instant::now());
                            }
                        },
                    );
                    if !compact_bar
                        && named_chip(
                            ui,
                            self.mods.favourites_view,
                            &format!("{}  Favourites  {starred}", icon::STARRED),
                            &format!("Favourites {starred}"),
                        )
                    {
                        self.mods.favourites_view = !self.mods.favourites_view;
                        // Drop the old view, including an in-flight lookup. Even an empty list must open empty.
                        self.mods.favourites_loading = None;
                        self.mods.favourites_asked.clear();
                        self.mods.favourite_results = Arc::default();
                        self.mods.favourite_missing.clear();
                        self.mods.favourite_queued.clear();
                        self.mods.favourites_error.clear();
                    }
                    if has_history {
                        MenuButton::new("History").config(menu_config()).ui(ui, |ui| {
                            let items: Vec<_> = self.engine.config().mod_searches.iter().take(MOD_SEARCHES_SHOWN).cloned().collect();
                            for item in &items {
                                let label = format!("{}  {} found", mods::search_label(&item.term, item.sort), item.results);
                                if menu_item(ui, &label) {
                                    self.mods.query.term.clone_from(&item.term);
                                    self.mods.query.sort = item.sort;
                                    search = true;
                                }
                            }
                            menu_line(ui);
                            if menu_danger(ui, true, "Clear history...", "") {
                                self.mods.clearing_history = true;
                            }
                        });
                    }
                });
            }
            // The chosen categories stay in sight, and a click takes one away.
            let chosen: Vec<(u64, bool)> = self
                .mods
                .query
                .categories
                .iter()
                .map(|id| (*id, true))
                .chain(self.mods.query.excluded.iter().map(|id| (*id, false)))
                .collect();
            if !chosen.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for (id, include) in chosen {
                        let name = self
                            .mods
                            .categories
                            .iter()
                            .find(|c| c.id == id)
                            .map_or_else(|| format!("Category {id}"), |c| c.name.clone());
                        let label = format!("{}{name}", if include { "" } else { "Not " });
                        if named_chip(ui, include, &format!("{label}  {}", icon::CLOSE), &format!("Remove filter {label}")) {
                            self.mods.query.categories.retain(|i| *i != id);
                            self.mods.query.excluded.retain(|i| *i != id);
                            search = true;
                        }
                    }
                    if ui.button("Clear all").clicked() {
                        self.mods.query.categories.clear();
                        self.mods.query.excluded.clear();
                        search = true;
                    }
                });
            }
        });
        let plugin_query = looks_like_plugin_query(&self.mods.query.term) || looks_like_plugin_query(&self.mods.term_sent);
        if plugin_query {
            if banner(
                ui,
                ACCENT,
                "ArkAPI server plugins are managed separately from CurseForge game mods.",
                Some("Open Server plugins"),
            ) {
                open_plugins = true;
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Looking for ArkAPI plugins?").small().color(MUTED));
                if ui.link("Open Server plugins").clicked() {
                    open_plugins = true;
                }
            });
        }
        if search {
            self.mods.query.page = 0;
            self.mods.favourites_view = false;
            self.mods.history_pending = Some((self.mods.query.term.trim().to_string(), self.mods.query.sort));
            if self.mods.categories.is_empty() && self.mods.loading_categories.is_none() {
                self.mods.categories_tried = None;
                self.load_categories(&ctx);
            }
            self.start_search(&ctx);
        }
        if open_plugins {
            self.open_page(Page::ServerApi);
        }
    }

    /// A result's buttons, from the right. `view` offers its CurseForge page too.
    fn result_buttons(&self, ui: &mut Ui, found: &ModInfo, added: bool, starred: bool, acts: &mut BrowseActs, view: bool) {
        ui.add_enabled_ui(!self.locked, |ui| {
            if added {
                if remove_button(ui, ("browse", found.id)) {
                    acts.remove = Some(found.id);
                }
                let pill_text = format!("{}  Added", icon::CHECK);
                let pill_width = ui
                    .painter()
                    .layout_no_wrap(pill_text.clone(), egui::FontId::proportional(scale::SMALL), GOOD)
                    .size()
                    .x
                    + 16.0;
                ui.allocate_ui_with_layout(
                    egui::vec2(pill_width, BUTTON_HEIGHT),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        named_pill(ui, &pill_text, "Added", GOOD);
                    },
                );
            } else if icon_button(ui, icon::ADD, "Add", Look::Plain)
                .on_hover_text("Add to this server")
                .clicked()
            {
                acts.add = Some((found.id, found.name.clone()));
            }
        });
        if ui.button("Details").on_hover_text("Everything about this mod").clicked() {
            acts.details = Some(found.clone());
        }
        if view {
            if let Some(url) = found.links.website.as_ref().filter(|u| mods::curseforge_page(u)) {
                if ui.button("View").on_hover_text("Open its CurseForge page").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
            }
        }
        if star_button(ui, starred, &found.name).clicked() {
            acts.star = Some(found.id);
        }
    }

    /// One result as a card: its picture, facts and summary beside its buttons.
    fn result_card(&self, ui: &mut Ui, found: &ModInfo, added: bool, starred: bool, acts: &mut BrowseActs) {
        // In a small window the buttons would squeeze the text to a few letters, so they go under it.
        let narrow = ui.available_width() < 640.0;
        row_frame(ui, false, |ui| {
            let mut buttons = |ui: &mut Ui| self.result_buttons(ui, found, added, starred, acts, true);
            let body = |ui: &mut Ui| {
                mod_picture(ui, self.mods.pictures.get(&found.id), &found.name, RESULT_PICTURE, true);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.add(egui::Label::new(RichText::new(&found.name).strong().size(scale::LEAD)).truncate());
                    ui.add(egui::Label::new(RichText::new(&found.line).color(MUTED)).truncate());
                    ui.add(egui::Label::new(RichText::new(&found.summary)).wrap());
                    ui.add(egui::Label::new(RichText::new(&found.details).small().color(MUTED)).truncate())
                        .on_hover_text(&found.details);
                });
            };
            if narrow {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), body);
                ui.allocate_ui_with_layout(
                    egui::Vec2::new(ui.available_width(), BUTTON_HEIGHT),
                    egui::Layout::right_to_left(egui::Align::Center),
                    buttons,
                );
            } else {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    buttons(ui);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), body);
                });
            }
        });
    }

    /// One result as a single line: a small picture, the name, downloads and the buttons.
    fn result_line(&self, ui: &mut Ui, found: &ModInfo, added: bool, starred: bool, acts: &mut BrowseActs) {
        compact_frame(ui, |ui| {
            // A set height: a centred layout here would stretch each row to the bottom of the page.
            ui.allocate_ui_with_layout(
                egui::Vec2::new(ui.available_width(), BUTTON_HEIGHT),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    self.result_buttons(ui, found, added, starred, acts, false);
                    ui.label(RichText::new(format!("{} downloads", mods::short_count(found.downloads))).color(MUTED));
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        mod_picture(ui, self.mods.pictures.get(&found.id), &found.name, LIST_PICTURE, true);
                        ui.add(egui::Label::new(RichText::new(&found.name).strong()).truncate());
                    });
                },
            );
        });
    }

    fn browse_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        // The saved page size is used from the first search on.
        let (size, compact, favourites) = {
            let config = self.engine.config();
            (
                mods::page_size(config.mod_page_size),
                config.mod_compact,
                config.favourite_mods.clone(),
            )
        };
        self.mods.query.per_page = size;
        // A picture run never connects to anything.
        if self.screenshot.is_none() {
            self.load_categories(ui.ctx());
        }
        self.search_bar(ui);
        let viewing = self.mods.favourites_view;
        // One try when the results open. Never request the hidden results behind Favourites.
        if !viewing && !self.mods.searched && self.mods.error.is_empty() && self.mods.searching.is_none() && self.screenshot.is_none() {
            self.start_search(ui.ctx());
        }
        if viewing && self.mods.favourites_loading.is_none() && self.mods.favourites_asked != favourites {
            if favourites.iter().all(|id| self.mods.favourites_asked.contains(id)) {
                // Only stars were taken away, so the rest are still right.
                let kept: Vec<ModInfo> = self
                    .mods
                    .favourite_results
                    .iter()
                    .filter(|m| favourites.contains(&m.id))
                    .cloned()
                    .collect();
                self.mods.favourite_results = Arc::new(kept);
                self.mods.favourite_missing.retain(|id| favourites.contains(id));
                self.mods.favourite_queued.retain(|id| favourites.contains(id));
                self.mods.favourites_asked.clone_from(&favourites);
            } else if self.screenshot.is_none() {
                self.load_favourites(favourites.clone(), ui.ctx());
            }
        }
        let error = if viewing { &self.mods.favourites_error } else { &self.mods.error };
        let failed = !error.is_empty();
        if failed && banner(ui, BAD, error, Some("Try again")) && self.screenshot.is_none() {
            if viewing {
                self.load_favourites(favourites.clone(), ui.ctx());
            } else {
                self.page_to(ui.ctx(), self.mods.query.page);
            }
        }
        let results = if viewing {
            Arc::clone(&self.mods.favourite_results)
        } else {
            Arc::clone(&self.mods.results)
        };
        let busy = if viewing {
            self.mods.favourites_loading.is_some()
        } else {
            self.mods.searching.is_some()
        };
        // Stars on mods CurseForge no longer lists would count for ever, so they can be let go.
        if viewing && !busy && !failed && self.mods.favourites_asked == favourites && self.screenshot.is_none() {
            if !self.mods.favourite_queued.is_empty() {
                let count = self.mods.favourite_queued.len();
                if banner(
                    ui,
                    WARN,
                    &format!("CurseForge lookup is still pending for {}.", plural(count, "favourite")),
                    Some("Try again"),
                ) {
                    self.load_favourites(favourites.clone(), ui.ctx());
                }
            }
            let gone = self.mods.favourite_missing.clone();
            if !gone.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    let who = if gone.len() == 1 {
                        "1 favourite is".to_string()
                    } else {
                        format!("{} favourites are", gone.len())
                    };
                    ui.label(RichText::new(format!("{who} no longer on CurseForge.")).color(MUTED));
                    if ui.button("Remove them").clicked() {
                        self.engine.config().favourite_mods.retain(|id| !gone.contains(id));
                        self.engine.touched(Instant::now());
                    }
                });
            }
        }
        let paged = !viewing && (!results.is_empty() || self.mods.query.page > 0 || self.mods.pagination.has_more());
        if !viewing && !failed && self.mods.term_sent.trim() != self.mods.query.term.trim() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(MUTED, "Press Enter or Search to apply your new search.");
                if ui.button("Undo typing").clicked() {
                    self.mods.query.term.clone_from(&self.mods.term_sent);
                }
            });
        }
        let height = (ui.available_height() - if paged { 44.0 } else { 0.0 }).max(0.0);
        let mut acts = BrowseActs::default();
        egui::ScrollArea::vertical().max_height(height).auto_shrink(false).show(ui, |ui| {
            if results.is_empty() && (!failed || busy) {
                card(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(12.0);
                        if busy {
                            super::theme::busy(ui);
                            ui.label(
                                RichText::new(if viewing {
                                    "Loading your favourites..."
                                } else {
                                    "Searching CurseForge..."
                                })
                                .color(MUTED),
                            );
                        } else {
                            let hint = if viewing {
                                if favourites.is_empty() {
                                    "No favourites yet. Click the star on a mod to keep it here."
                                } else {
                                    "None of your favourites could be loaded."
                                }
                            } else if self.mods.searched {
                                "Nothing found. Try other words or fewer categories."
                            } else {
                                "Search by name, or choose Featured, Popular or Recently updated."
                            };
                            ui.label(RichText::new(hint).color(MUTED));
                        }
                        ui.add_space(12.0);
                    });
                });
            }
            let width_px = ui.available_width().round() as u32;
            let key = (viewing, compact, width_px, Arc::as_ptr(&results) as usize, results.len());
            if self.mods.browse_heights_key != Some(key) {
                self.mods.browse_heights.clear();
                self.mods.browse_heights.resize(results.len(), None);
                self.mods.browse_stride = None;
                self.mods.browse_heights_key = Some(key);
            }
            let clip = ui.clip_rect();
            let spacing = ui.spacing().item_spacing.y;
            let mut stride = self.mods.browse_stride;
            let added_set: HashSet<u64> = server.mods.iter().copied().collect();
            let fav_set: HashSet<u64> = favourites.iter().copied().collect();
            for (row_idx, found) in results.iter().enumerate() {
                let top = ui.cursor().top();
                if let Some(h) = self.mods.browse_heights.get(row_idx).copied().flatten().or(stride) {
                    if top + h < clip.top() || top > clip.bottom() {
                        ui.allocate_space(egui::Vec2::new(ui.available_width(), (h - spacing).max(0.0)));
                        continue;
                    }
                }
                let (added, starred) = (added_set.contains(&found.id), fav_set.contains(&found.id));
                // Keyed by row position rather than mod ID so paging reuses the same egui widget slots.
                ui.push_id(row_idx, |ui| {
                    if compact {
                        self.result_line(ui, found, added, starred, &mut acts);
                    } else {
                        self.result_card(ui, found, added, starred, &mut acts);
                    }
                });
                let h = ui.cursor().top() - top;
                if let Some(slot) = self.mods.browse_heights.get_mut(row_idx) {
                    *slot = Some(h);
                }
                stride = Some(h);
            }
            self.mods.browse_stride = stride;
        });
        if let Some((id, name)) = acts.add.filter(|_| !self.locked) {
            self.add_mod(index, id, Some(name));
            self.engine.toast("Added to this server’s mod list.");
        }
        if let Some(id) = acts.remove.filter(|_| !self.locked) {
            self.edit(index, |s| {
                s.remove_mod(id);
                true
            });
            self.mods.measure_again();
            self.engine.toast("Mod removed from this server");
        }
        if let Some(id) = acts.star {
            self.toggle_favourite(id);
        }
        if let Some(found) = acts.details {
            self.mods.details = Some(Arc::new(found));
        }
        if paged {
            let ctx = ui.ctx().clone();
            ui.horizontal(|ui| {
                let idle = self.mods.searching.is_none();
                if icon_button_if(ui, self.mods.query.page > 0 && idle, icon::CHEVRON_LEFT, "Previous", Look::Plain).clicked() {
                    self.page_to(&ctx, self.mods.query.page - 1);
                }
                let place = self.mods.pagination;
                let label = if results.is_empty() {
                    format!("Page {}", self.mods.query.page + 1)
                } else {
                    format!("Showing {}-{} of {} mods", place.index + 1, place.last(), place.total)
                };
                ui.label(RichText::new(label).color(MUTED));
                let next = ui.add_enabled(
                    place.has_more() && idle,
                    egui::Button::new(format!("Next  {}", icon::CHEVRON_RIGHT)),
                );
                if spoken(next, "Next").clicked() {
                    self.page_to(&ctx, self.mods.query.page + 1);
                }
            });
        }
    }

    /// Select all, invert and clear, then what to do with the ticked mods.
    fn picking_bar(&mut self, ui: &mut Ui, server: &Server, visible: &[usize], bulk: &mut Option<mods::Bulk>) {
        let shown: Vec<u64> = visible.iter().map(|position| server.mods[*position]).collect();
        // Sets, as this runs on every frame and the list can hold thousands, all of them picked.
        let on_server: HashSet<u64> = server.mods.iter().copied().collect();
        self.mods.picked.retain(|id| on_server.contains(id));
        let shown_set: HashSet<u64> = shown.iter().copied().collect();
        let count = self.mods.picked.len();
        let locked = self.locked;
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let hidden = self.mods.picked.iter().filter(|id| !shown_set.contains(id)).count();
                let words = match (count, hidden) {
                    (0, _) => "Tick the mods you want to change".to_string(),
                    (_, 0) => format!("{} picked", plural(count, "mod")),
                    _ => format!("{} picked, {hidden} not shown by the filter", plural(count, "mod")),
                };
                ui.label(RichText::new(words).strong());
                if ui.button("Select all").on_hover_text("Ticks every mod the list shows").clicked() {
                    self.mods.picked.extend(shown.iter().copied());
                }
                if ui
                    .button("Invert")
                    .on_hover_text("Ticks what is unticked and unticks what is ticked")
                    .clicked()
                {
                    let flipped = mods::inverted(&shown, &self.mods.picked);
                    self.mods.picked.retain(|id| !shown_set.contains(id));
                    self.mods.picked.extend(flipped);
                }
                if ui.button("Clear").on_hover_text("Unticks everything").clicked() {
                    self.mods.picked.clear();
                }
            });
            ui.horizontal_wrapped(|ui| {
                for (label, what) in [
                    ("Turn on", mods::Bulk::On),
                    ("Turn off", mods::Bulk::Off),
                    ("Make passive", mods::Bulk::Passive),
                    ("Make normal", mods::Bulk::Normal),
                ] {
                    if ui
                        .add_enabled(count > 0 && !locked, egui::Button::new(label))
                        .on_disabled_hover_text(if locked { LOCKED } else { TICK_FIRST })
                        .clicked()
                    {
                        *bulk = Some(what);
                    }
                }
                let save = ui
                    .add_enabled(count > 0, egui::Button::new("Save files to a folder..."))
                    .on_disabled_hover_text(TICK_FIRST);
                if save
                    .on_hover_text("Downloads the picked mods' server files so you can share them or use them offline")
                    .clicked()
                {
                    let ids: Vec<u64> = server.mods.iter().copied().filter(|id| self.mods.picked.contains(id)).collect();
                    self.ask_download_folder(ui.ctx(), server, ids);
                }
                let pages = ui
                    .add_enabled(count > 0, egui::Button::new("Open download pages"))
                    .on_disabled_hover_text(TICK_FIRST);
                if pages
                    .on_hover_text("Opens each picked mod's CurseForge page in your browser, half a second apart")
                    .clicked()
                {
                    let links: Vec<String> = server
                        .mods
                        .iter()
                        .filter(|id| self.mods.picked.contains(id))
                        .map(|id| mods::page_link(*id, self.mods.checks.get(id).and_then(|c| c.website.as_deref())))
                        .collect();
                    let pages = mods::pages_to_open(&links);
                    if pages.is_empty() {
                        self.engine.toast("There are no pages to open");
                    } else if pages.len() > mods::ASK_ABOVE_PAGES {
                        self.mods.opening_pages = Some(pages);
                    } else {
                        self.engine.toast(format!("Opening {}", plural(pages.len(), "page")));
                        mods::open_pages(pages);
                    }
                }
                let collect = ui
                    .add_enabled(count > 0, egui::Button::new("Save as collection..."))
                    .on_disabled_hover_text(TICK_FIRST);
                if collect
                    .on_hover_text("Keeps the picked mods under a name, to add to any server later")
                    .clicked()
                {
                    let ids: Vec<u64> = server.mods.iter().copied().filter(|id| self.mods.picked.contains(id)).collect();
                    self.mods.saving_collection = Some((String::new(), ids, false));
                }
                if count > 0 && danger_if(ui, !locked, "Remove...").clicked() {
                    self.mods.removing_picked = true;
                }
                if ui.button("Done").clicked() {
                    self.mods.picking = false;
                    self.mods.picked.clear();
                }
            });
        });
        ui.add_space(4.0);
    }

    fn ask_download_folder(&mut self, ctx: &egui::Context, server: &Server, ids: Vec<u64>) {
        if self
            .mods
            .download
            .as_ref()
            .is_some_and(|(job, _)| crate::engine::lock(&job.outcome).is_none())
        {
            self.engine
                .toast("Mod files are already being saved. Wait for that to finish or cancel it.");
            return;
        }
        self.mods.download_ids.insert(server.endpoint.clone(), ids);
        let picker: Picker = Box::new(|| super::theme::picker().set_title("Choose a folder for the mod files").pick_folder());
        start_pick(ctx, ("mods-download", server.endpoint.clone()), picker);
    }

    fn begin_download(&mut self, ctx: &egui::Context, endpoint: &str, folder: std::path::PathBuf) {
        let ids = self.mods.download_ids.remove(endpoint).unwrap_or_default();
        if ids.is_empty() {
            return;
        }
        let key = self.engine.config().curseforge_key.clone();
        let job = Arc::new(mods::DownloadJob::default());
        self.mods.download = Some((job.clone(), folder.clone()));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            mods::download_to_folder(&key, &ids, &folder, &job);
            ctx.request_repaint();
        });
    }

    /// The pop-ups for removing the picked mods, and for the save-to-folder progress.
    fn bulk_windows(&mut self, ctx: &egui::Context, index: usize, server: &Server) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.mods.removing_picked {
            let names: Vec<String> = server
                .mods
                .iter()
                .filter(|id| self.mods.picked.contains(id))
                .map(|id| server.mod_name(*id))
                .collect();
            if names.is_empty() {
                self.mods.removing_picked = false;
            } else {
                let locked = self.locked;
                let (mut close, mut go) = (false, false);
                let shown = modal(ctx, "remove-picked-mods", |ui| {
                    ui.set_width(430.0);
                    close |= closable_title(ui, format!("Remove {}?", plural(names.len(), "mod")));
                    ui.label("They come off this server's list. Their files stay until you use Clean up folder under More.");
                    ui.add_space(4.0);
                    for name in names.iter().take(8) {
                        ui.label(RichText::new(name).color(MUTED));
                    }
                    if names.len() > 8 {
                        ui.label(RichText::new(format!("and {} more", names.len() - 8)).color(MUTED));
                    }
                    ui.add_space(4.0);
                    actions(ui, |ui| {
                        go = danger_if(ui, !locked, "Remove").on_disabled_hover_text(LOCKED).clicked();
                        close |= ui.button("Cancel").clicked();
                    });
                });
                close |= escaped(ctx, &shown);
                if go && !self.locked {
                    let ids: Vec<u64> = self.mods.picked.iter().copied().collect();
                    let mut count = 0;
                    self.edit(index, |s| {
                        count = mods::apply_bulk(s, &ids, mods::Bulk::Remove);
                        true
                    });
                    self.mods.measure_again();
                    self.mods.picked.clear();
                    self.engine.toast(bulk_text(mods::Bulk::Remove, count));
                }
                self.mods.removing_picked = !(close || (go && !self.locked));
            }
        }
        let Some((job, folder)) = self.mods.download.clone() else { return };
        let outcome = crate::engine::lock(&job.outcome).clone();
        // Out of the way while it runs, when asked; the result is always shown.
        if self.mods.download_hidden && outcome.is_none() {
            return;
        }
        self.mods.download_hidden = false;
        let (mut close, mut hide) = (false, false);
        let shown = modal(ctx, "save-mod-files", |ui| {
            ui.set_width(430.0);
            close |= closable_title(ui, "Saving mod files");
            match &outcome {
                None => {
                    let (total, done) = (job.total.load(Relaxed), job.done.load(Relaxed));
                    ui.label(RichText::new(format!("Saving to {}", folder.display())).color(MUTED));
                    // Not animated, as egui's animated bar redraws on every frame for the whole download.
                    ui.add(if total == 0 {
                        egui::ProgressBar::new(0.0).text("Looking up the files...")
                    } else {
                        egui::ProgressBar::new(done as f32 / total as f32).text(format!("{done} of {total}"))
                    });
                    let current = crate::engine::lock(&job.current).clone();
                    if !current.is_empty() {
                        ui.label(RichText::new(current).color(MUTED));
                    }
                    let stopping = job.cancel.load(Relaxed);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!stopping, egui::Button::new(if stopping { "Stopping..." } else { "Cancel" }))
                            .clicked()
                        {
                            job.cancel.store(true, Relaxed);
                        }
                        hide = ui
                            .button("Hide")
                            .on_hover_text("It carries on, and the Mods page shows how far it is")
                            .clicked();
                    });
                    ctx.request_repaint_after(no_faster(Duration::from_millis(250)));
                }
                Some(result) => {
                    if let Some(error) = &result.error {
                        ui.label(RichText::new(error).color(BAD));
                    } else {
                        let stopped = if result.cancelled { " You stopped it early." } else { "" };
                        ui.label(format!("Saved {} to {}.{stopped}", plural(result.saved, "file"), folder.display()));
                        for (name, why) in result.failed.iter().take(6) {
                            ui.label(RichText::new(format!("{name}: {why}")).color(WARN));
                        }
                        if result.failed.len() > 6 {
                            ui.label(RichText::new(format!("and {} more didn't download", result.failed.len() - 6)).color(MUTED));
                        }
                    }
                    ui.add_space(4.0);
                    actions(ui, |ui| {
                        if result.saved > 0 && primary(ui, "Open folder").clicked() {
                            self.open_folder(&folder.to_string_lossy());
                        }
                        close |= ui.button("Close").clicked();
                    });
                }
            }
        });
        // Close and Escape hide an active download. Only Cancel asks the worker to stop.
        close |= escaped(ctx, &shown);
        self.mods.download_hidden = hide || (close && outcome.is_none());
        if close && outcome.is_some() {
            self.mods.download = None;
        }
    }

    /// How a save-to-folder run that was hidden is going.
    fn download_strip(&mut self, ui: &mut Ui) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some((job, _)) = self.mods.download.clone().filter(|_| self.mods.download_hidden) else {
            return;
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let (total, done) = (job.total.load(Relaxed), job.done.load(Relaxed));
                ui.label(if total == 0 {
                    "Saving mod files. Looking up the files...".to_string()
                } else {
                    format!("Saving mod files: {done} of {total}")
                });
                let stopping = job.cancel.load(Relaxed);
                if ui
                    .add_enabled(!stopping, egui::Button::new(if stopping { "Stopping..." } else { "Cancel" }))
                    .clicked()
                {
                    job.cancel.store(true, Relaxed);
                }
                if ui.button("Show").clicked() {
                    self.mods.download_hidden = false;
                }
            });
        });
        ui.ctx().request_repaint_after(no_faster(Duration::from_secs(1)));
    }

    /// The pop-ups of the browser and the list: mod details, collections, and the questions asked first.
    fn browser_windows(&mut self, ctx: &egui::Context, index: usize, server: &Server) {
        if self.mods.clearing_history {
            let (mut close, mut go) = (false, false);
            let shown = modal(ctx, "clear-mod-history", |ui| {
                ui.set_width(380.0);
                close |= closable_title(ui, "Clear all search history?");
                ui.label("The searches you made in the mod browser are forgotten. Your favourites stay.");
                ui.add_space(4.0);
                actions(ui, |ui| {
                    go = danger(ui, "Clear history").clicked();
                    close |= ui.button("Cancel").clicked();
                });
            });
            close |= escaped(ctx, &shown);
            if go {
                self.engine.config().mod_searches.clear();
                self.engine.touched(Instant::now());
                self.engine.toast("Search history cleared");
            }
            self.mods.clearing_history = !(close || go);
        }
        if let Some(pages) = self.mods.opening_pages.take() {
            let (mut close, mut go) = (false, false);
            let shown = modal(ctx, "open-download-pages", |ui| {
                ui.set_width(400.0);
                close |= closable_title(ui, format!("Open {} in your browser?", plural(pages.len(), "page")));
                ui.label(format!("They open half a second apart. At most {} open at once.", mods::MAX_PAGES));
                ui.add_space(4.0);
                actions(ui, |ui| {
                    go = primary(ui, "Open them").clicked();
                    close |= ui.button("Cancel").clicked();
                });
            });
            close |= escaped(ctx, &shown);
            if go {
                self.engine.toast(format!("Opening {}", plural(pages.len(), "page")));
                mods::open_pages(pages);
            } else if !close {
                self.mods.opening_pages = Some(pages);
            }
        }
        self.details_window(ctx, index, server);
        self.collection_windows(ctx, index, server);
    }

    /// Everything the search returned about one mod, with the buttons to use it.
    fn details_window(&mut self, ctx: &egui::Context, index: usize, server: &Server) {
        let Some(found) = self.mods.details.clone() else { return };
        let added = server.mods.contains(&found.id);
        let starred = self.engine.config().favourite_mods.contains(&found.id);
        let link = mods::page_link(found.id, found.links.website.as_deref());
        let facts = mods::detail_lines(&found);
        let (mut add, mut open, mut star, mut close) = (false, false, false, false);
        let locked = self.locked;
        let shown = modal(ctx, "mod-details", |ui| {
            ui.set_width(520.0);
            close |= closable_title(ui, &found.name);
            egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() - 280.0).max(100.0))
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        mod_picture(ui, self.mods.pictures.get(&found.id), &found.name, RESULT_PICTURE, true);
                        egui::Grid::new("mod-facts").num_columns(2).spacing([14.0, 4.0]).show(ui, |ui| {
                            for (label, value) in &facts {
                                ui.label(RichText::new(*label).color(MUTED));
                                ui.add(egui::Label::new(value.as_str()).wrap());
                                ui.end_row();
                            }
                        });
                    });
                    if !found.summary.is_empty() {
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(found.summary.as_str()).wrap());
                    }
                });
            ui.add_space(10.0);
            let add_label = if added {
                "Already on this server"
            } else if locked {
                "Add to server (locked)"
            } else {
                "Add to server"
            };
            let first = button_row(
                ui,
                &[
                    (add_label, if added || locked { Look::Plain } else { Look::Primary }),
                    ("Open on CurseForge", Look::Plain),
                ],
            );
            ui.add_space(6.0);
            let star_label = format!("{}  Favourite", if starred { icon::STARRED } else { icon::STAR });
            let second = button_row(ui, &[(star_label.as_str(), Look::Plain), ("Close", Look::Plain)]);
            label_favourite(&second[0], starred, &found.name);
            add = first[0].clicked() && !added && !locked;
            open = first[1].clicked();
            star = second[0]
                .clone()
                .on_hover_text(if starred { "Remove from favourites" } else { "Add to favourites" })
                .clicked();
            close |= second[1].clicked();
        });
        close |= escaped(ctx, &shown);
        if add {
            self.add_mod(index, found.id, Some(found.name.clone()));
            self.engine.toast("Added to this server’s mod list.");
        }
        if open {
            ctx.open_url(egui::OpenUrl::new_tab(&link));
            self.engine.toast("Opening its CurseForge page");
        }
        if star {
            self.toggle_favourite(found.id);
        }
        if close {
            self.mods.details = None;
        }
    }

    /// Naming a new collection, and the list of saved ones.
    fn collection_windows(&mut self, ctx: &egui::Context, index: usize, server: &Server) {
        if let Some((mut name, ids, mut sure)) = self.mods.saving_collection.take() {
            let (mut close, mut save) = (false, false);
            let shown = modal(ctx, "save-collection", |ui| {
                ui.set_width(430.0);
                close |= closable_title(ui, "Save as collection");
                ui.label(
                    RichText::new(format!(
                        "Keeps {} under a name, so you can add them to any server later from Collections.",
                        plural(ids.len(), "mod")
                    ))
                    .color(MUTED),
                );
                ui.add_space(4.0);
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut name)
                        .hint_text("Collection name")
                        .char_limit(mods::MAX_COLLECTION_NAME)
                        .desired_width(f32::INFINITY),
                );
                if ui.memory(|m| m.focused().is_none()) {
                    edit.request_focus();
                }
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                // A new name asks again, as a collection with the same name is replaced.
                if edit.changed() {
                    sure = false;
                }
                let verdict = mods::collection_name(&name);
                if let (Err(why), false) = (&verdict, name.trim().is_empty()) {
                    ui.label(RichText::new(*why).color(BAD));
                }
                if sure {
                    ui.label(RichText::new(format!("A collection called {} is already saved. Replace it?", name.trim())).color(WARN));
                }
                ui.add_space(4.0);
                let mut confirm = false;
                actions(ui, |ui| {
                    ui.add_enabled_ui(verdict.is_ok(), |ui| {
                        let button = if sure { danger(ui, "Replace") } else { primary(ui, "Save") };
                        confirm = button.on_disabled_hover_text("Give it a name first").clicked();
                    });
                    close |= ui.button("Cancel").clicked();
                });
                if edit.changed() {
                    self.mods.collection_taken = None;
                }
                if (confirm || enter) && verdict.is_ok() && self.mods.collection_taken.is_none() {
                    if sure {
                        save = true;
                    } else {
                        // Looked up off this thread, as the folder can be on a slow drive.
                        let (tx, rx) = mpsc::channel();
                        let (wanted, ctx) = (name.clone(), ctx.clone());
                        std::thread::spawn(move || {
                            let _ = tx.send(mods::collection_exists(&mods::collections_dir(), &wanted));
                            ctx.request_repaint();
                        });
                        self.mods.collection_taken = Some(rx);
                    }
                }
                match self.mods.collection_taken.as_ref().map(Receiver::try_recv) {
                    Some(Ok(taken)) => {
                        self.mods.collection_taken = None;
                        (sure, save) = (taken, !taken);
                        ui.ctx().request_repaint();
                    }
                    Some(Err(mpsc::TryRecvError::Disconnected)) => self.mods.collection_taken = None,
                    Some(Err(mpsc::TryRecvError::Empty)) => drop(super::theme::busy(ui)),
                    None => {}
                }
            });
            close |= escaped(ctx, &shown);
            // A name check can finish on the same frame as Cancel, Escape or the title-bar close.
            if save && !close {
                let passive: HashSet<u64> = server.passive_mods.iter().copied().collect();
                let dev: HashSet<u64> = server.dev_mods.iter().copied().collect();
                let kept: Vec<mods::CollectionMod> = ids
                    .iter()
                    .map(|id| mods::CollectionMod {
                        id: *id,
                        name: server.mod_name(*id),
                        passive: passive.contains(id),
                        dev: dev.contains(id),
                    })
                    .collect();
                // Written off this thread, as the folder can be on a slow drive, and the list is read again after it.
                self.read_collections(ctx, Some(CollectionChange::Save(name.clone(), kept)));
            }
            if !(close || save) {
                self.mods.saving_collection = Some((name, ids, sure));
            } else {
                self.mods.collection_taken = None;
            }
        }
        if !self.mods.collections_open {
            return;
        }
        // The folder is read off this thread. The list on show stays until a newer one has been read.
        match self.mods.collections_loading.as_ref().map(Receiver::try_recv) {
            Some(Ok(found)) => {
                self.mods.collections_loading = None;
                self.mods.collections = Some(found);
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.mods.collections_loading = None;
                self.mods.collections_open = false;
                self.engine.toast_error("The collections task stopped. Open Collections to retry.");
                return;
            }
            Some(Err(mpsc::TryRecvError::Empty)) => ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(250))),
            None => {}
        }
        if self.mods.collections.is_none() && self.mods.collections_loading.is_none() {
            self.read_collections(ctx, None);
        }
        let list = self.mods.collections.take();
        let loading = list.is_none();
        let list = list.unwrap_or_default();
        let (mut close, mut add, mut delete): (bool, Option<usize>, Option<String>) = (false, None, None);
        let locked = self.locked;
        let shown = modal(ctx, "mod-collections", |ui| {
            ui.set_width(520.0);
            close |= closable_title(ui, "Collections");
            if loading {
                ui.label(RichText::new("Loading...").color(MUTED));
            } else if list.is_empty() {
                ui.label(RichText::new("No collections yet. Use Save as collection under More, or in Select mode.").color(MUTED));
            }
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for (position, collection) in list.iter().enumerate() {
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(ui.available_width(), BUTTON_HEIGHT),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if remove_button(ui, ("collection", collection.file.as_str())) {
                                delete = Some(collection.file.clone());
                            }
                            if ui
                                .add_enabled(!locked, egui::Button::new("Add to this server"))
                                .on_hover_text("Adds the mods this server doesn't have and keeps the ones it has")
                                .on_disabled_hover_text(LOCKED)
                                .clicked()
                            {
                                add = Some(position);
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(RichText::new(&collection.name).strong()).truncate());
                                ui.label(RichText::new(plural(collection.mods.len(), "mod")).color(MUTED));
                            });
                        },
                    );
                }
            });
            ui.add_space(6.0);
            close |= ui.button("Close").clicked();
        });
        close |= escaped(ctx, &shown);
        if let Some(position) = add {
            let missing = mods::missing_from(&list[position], &server.mods);
            let mut added = 0usize;
            if !missing.is_empty() {
                self.edit(index, |s| {
                    let mut have: HashSet<u64> = s.mods.iter().copied().collect();
                    let mut passive: HashSet<u64> = s.passive_mods.iter().copied().collect();
                    let mut dev: HashSet<u64> = s.dev_mods.iter().copied().collect();
                    for found in missing {
                        if have.insert(found.id) {
                            s.mods.push(found.id);
                            added += 1;
                        }
                        if !found.name.trim().is_empty() {
                            s.mod_names.insert(found.id, found.name);
                        }
                        if found.passive && passive.insert(found.id) {
                            s.passive_mods.push(found.id);
                        }
                        if found.dev && dev.insert(found.id) {
                            s.dev_mods.push(found.id);
                        }
                    }
                    added > 0
                });
            }
            self.engine.toast(if added == 0 {
                "This server already has them all".to_string()
            } else {
                format!("Added {} from {}", plural(added, "mod"), list[position].name)
            });
        }
        if let Some(file) = delete {
            self.read_collections(ctx, Some(CollectionChange::Delete(file)));
        }
        self.mods.collections = (!loading).then_some(list);
        self.mods.collections_open = !close;
    }

    /// Reads the saved collections off the window's thread, after making `change` when it is given.
    fn read_collections(&mut self, ctx: &egui::Context, change: Option<CollectionChange>) {
        let (tx, rx) = mpsc::channel();
        let (engine, ctx) = (self.engine.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _turn = crate::engine::lock(&COLLECTIONS_TURN);
            let dir = mods::collections_dir();
            match change {
                Some(CollectionChange::Delete(file)) => {
                    if let Err(error) = mods::delete_collection(&dir, &file) {
                        engine.toast(format!("Could not delete the collection: {error}"));
                    }
                }
                Some(CollectionChange::Save(name, kept)) => {
                    let saved = mods::save_collection(&dir, &name, kept);
                    engine.toast(saved.map_or_else(
                        |e| format!("Could not save the collection: {e}"),
                        |()| "Collection saved".to_string(),
                    ));
                }
                None => {}
            }
            let _ = tx.send(mods::load_collections(&dir));
            ctx.request_repaint();
        });
        self.mods.collections_loading = Some(rx);
    }

    /// Sends this server's mod list to the servers ticked, merged into theirs or replacing theirs.
    /// The host synchronises saved lists. A draft would make the preview disagree
    /// with the source or overwrite the result when a target is saved later.
    fn mod_sync_refusal(&self, pick: &SyncMods) -> Option<String> {
        let link = self.client.as_ref()?;
        if let Some(reason) = link.refusal("modUpdate") {
            return Some(reason);
        }
        let view = crate::remote_host::lock(&link.session.view);
        view.drafts
            .iter()
            .any(|draft| {
                draft.group == "mods"
                    && matches!(
                        draft.field.as_str(),
                        "mods" | "disabled_mods" | "dev_mods" | "passive_mods" | "mod_names"
                    )
                    && (draft.profile_id == pick.source || pick.targets.contains(&draft.profile_id))
            })
            .then(|| "Save or discard mod list edits on this server and the selected servers before syncing.".to_owned())
    }

    fn sync_window(&mut self, ctx: &egui::Context, index: usize) {
        let Some(mut pick) = self.mods.sync.take() else { return };
        let servers: Vec<(String, String, bool, bool)> = {
            let config = self.engine.config();
            if config.servers.get(index).is_none_or(|s| s.endpoint != pick.source) {
                return;
            }
            let live = self.engine.live();
            config
                .servers
                .iter()
                .enumerate()
                .filter(|(i, s)| *i != index && !s.endpoint.is_empty())
                .map(|(i, s)| {
                    let state = live.get(i).map(|l| l.state);
                    let running = state != Some(crate::engine::State::Stopped);
                    let locked = match state {
                        Some(crate::engine::State::Stopped) => false,
                        Some(crate::engine::State::Starting | crate::engine::State::Running | crate::engine::State::Stopping) => {
                            config.lock_while_running && self.unlocked.as_deref() != Some(s.endpoint.as_str())
                        }
                        _ => true,
                    };
                    (s.endpoint.clone(), s.name.clone(), running, locked)
                })
                .collect()
        };
        let before_targets = pick.targets.len();
        pick.targets
            .retain(|id| servers.iter().any(|(server_id, _, _, locked)| server_id == id && !*locked));
        if pick.targets.len() != before_targets {
            pick.sure = false;
        }
        let (mut close, mut go) = (false, false);
        let room = (ctx.content_rect().height() - 380.0).max(120.0);
        let shown = modal(ctx, "sync-mods", |ui| {
            ui.set_width(430.0);
            close |= closable_title(ui, "Sync mods to other servers");
            ui.horizontal(|ui| {
                if chip(ui, !pick.replace, "Merge") {
                    pick.replace = false;
                    pick.sure = false;
                }
                if chip(ui, pick.replace, "Replace") {
                    pick.replace = true;
                }
            });
            let hint = if pick.replace {
                "Each server you tick gets exactly this list, and loses mods that are only on it."
            } else {
                "Each server you tick gets the mods it is missing. Its own mods and settings stay."
            };
            ui.label(RichText::new(hint).color(MUTED));
            ui.add_space(4.0);
            if servers.len() > 1 {
                ui.horizontal(|ui| {
                    if ui.button("Select all").clicked() {
                        pick.targets = servers
                            .iter()
                            .filter(|(_, _, _, locked)| !*locked)
                            .map(|(id, ..)| id.clone())
                            .collect();
                        pick.sure = false;
                    }
                    if ui.button("Clear").clicked() {
                        pick.targets.clear();
                        pick.sure = false;
                    }
                });
            }
            egui::ScrollArea::vertical()
                .max_height(room)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (id, name, running, locked) in &servers {
                        let mut on = pick.targets.contains(id);
                        let label = if *locked {
                            format!("{name} (busy or settings locked)")
                        } else if *running {
                            format!("{name} (changes apply after a restart)")
                        } else {
                            name.clone()
                        };
                        let row = ui.make_persistent_id(("sync-target", id));
                        let toggle = ui.scope_builder(egui::UiBuilder::new().scope_id(row), |ui| {
                            if *locked {
                                ui.disable();
                            }
                            tick(ui, &mut on, label)
                        });
                        if toggle.inner.changed() {
                            pick.targets.retain(|t| t != id);
                            pick.sure = false;
                            if on {
                                pick.targets.push(id.clone());
                            }
                        }
                    }
                });
            ui.add_space(4.0);
            let refusal = self.mod_sync_refusal(&pick);
            if let Some(reason) = &refusal {
                pick.sure = false;
                ui.label(RichText::new(reason).color(WARN));
            } else if pick.sure {
                let count = plural(pick.targets.len(), "server");
                ui.label(
                    RichText::new(format!(
                        "This removes every mod on {count} that this server doesn't have, along with their mod settings. Replace them?"
                    ))
                    .color(WARN),
                );
            }
            actions(ui, |ui| {
                ui.add_enabled_ui(!pick.targets.is_empty() && refusal.is_none(), |ui| {
                    let none = refusal.as_deref().unwrap_or("Tick a server first");
                    if !pick.replace {
                        go = primary(ui, "Merge mods").on_disabled_hover_text(none).clicked();
                    } else if pick.sure {
                        go = danger(ui, "Yes, replace them").on_disabled_hover_text(none).clicked();
                    } else {
                        pick.sure = danger(ui, "Replace mods").on_disabled_hover_text(none).clicked();
                    }
                });
                close |= ui.button("Cancel").clicked();
            });
        });
        close |= escaped(ctx, &shown);
        if go {
            pick.targets
                .retain(|id| servers.iter().any(|(server_id, _, _, locked)| server_id == id && !*locked));
        }
        if go && !pick.targets.is_empty() && self.on_client() {
            // The host copies the list to each chosen server itself.
            let name = self.engine.config().servers.get(index).map(|s| s.name.clone()).unwrap_or_default();
            // Each running one unlocked here is asked for on its own, so the lock still holds for the others.
            let (open, rest): (Vec<String>, Vec<String>) = std::mem::take(&mut pick.targets)
                .into_iter()
                .partition(|id| self.open_while_running(id));
            let groups = open.into_iter().map(|id| vec![id]).chain((!rest.is_empty()).then_some(rest));
            for targets in groups {
                let built = super::client::Built::mods_sync(&pick.source, &name, &targets, pick.replace);
                self.client_send(Some(index), built);
            }
            close = true;
        } else if go && !pick.targets.is_empty() {
            let (changed, unchanged, skipped) =
                self.engine
                    .sync_mod_lists(&pick.source, &pick.targets, self.unlocked.as_deref(), pick.replace);
            if changed > 0 {
                self.touched();
            }
            let skipped = if skipped > 0 {
                format!(
                    " Skipped {} that were busy, locked, missing or had no source mods.",
                    plural(skipped, "server")
                )
            } else {
                String::new()
            };
            self.engine.toast(format!(
                "Changed {}. {unchanged} already matched.{skipped}",
                plural(changed, "server")
            ));
            close = true;
        }
        self.mods.sync = (!close).then_some(pick);
    }

    pub(super) fn mods_page(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.view_of(index) else { return };
        if self.on_client() {
            self.operations_connected(ui, index);
        } else {
            self.operations_compare(ui, index);
        }
        let key = self.engine.config().curseforge_key.trim().to_string();
        if self.mods.connection.as_deref() != Some(&key) {
            if self.mods.connection.is_some() {
                // A save to a folder carries on, and its window with the Cancel button stays.
                let download = self.mods.download.take();
                let importing = self.mods.importing.take();
                let (finding, hidden) = (self.mods.finding.take(), self.mods.download_hidden);
                self.mods = ModsState::default();
                self.mods.download = download;
                self.mods.download_hidden = hidden;
                self.mods.importing = importing;
                self.mods.finding = finding;
            }
            self.mods.connection = Some(key);
        }
        self.receive_mod_data(ui.ctx());
        self.mods.fetches(&server);
        self.receive_mod_import(index, &server.endpoint);
        let ctx = ui.ctx().clone();
        if let Some(path) = finished_pick(&ctx, ("mods-export", server.endpoint.clone())) {
            self.save_mod_list(&server, super::theme::export_path(path, "mods"));
        }
        if let Some(path) = finished_pick(&ctx, ("mods-markdown", server.endpoint.clone())) {
            self.save_markdown(&server, super::theme::export_path(path, "md"));
        }
        if let Some(path) = finished_pick(&ctx, ("mods-import", server.endpoint.clone())) {
            self.read_mod_import(&server.endpoint, ModImportSource::ListFile(path));
        }
        if let Some(path) = finished_pick(&ctx, ("mods-import-folder", server.endpoint.clone())) {
            self.read_mod_import(&server.endpoint, ModImportSource::Folder(path));
        }
        let progress = self.engine.mod_import_progress(&server.endpoint);
        if progress.is_some() || self.mods.importing.as_ref().is_some_and(|(id, _)| id == &server.endpoint) {
            ctx.request_repaint_after(no_faster(Duration::from_millis(200)));
        }
        if let Some(progress) = progress {
            banner(ui, MUTED, progress, None);
        }
        let running = self
            .engine
            .live()
            .get(index)
            .is_some_and(|l| l.state == crate::engine::State::Running);
        if running && !self.page_locked(index) {
            banner(ui, WARN, "The server is running. Mod changes apply after a restart.", None);
        }
        if let Some(path) = finished_pick(&ctx, ("mods-download", server.endpoint.clone())) {
            self.begin_download(&ctx, &server.endpoint, path);
        }
        self.sync_window(&ctx, index);
        self.bulk_windows(&ctx, index, &server);
        self.browser_windows(&ctx, index, &server);
        let installed = format!("On this server ({})", server.mods.len());
        marked_tabs(
            ui,
            &mut self.tab,
            &[installed.as_str(), "Browse CurseForge"],
            &[icon::MODS, icon::SEARCH],
        );
        if !self.mods.fetching()
            && banner(
                ui,
                WARN,
                "Automatic mod downloads are off. Check “Let the server download its own mods” under Advanced.",
                Some("Launch options"),
            )
        {
            self.open_page(super::Page::Launch);
            return;
        }
        self.download_strip(ui);
        self.show_pictures(&server, &ctx);
        match self.tab {
            0 => self.installed_tab(ui, index, &server),
            _ => self.browse_tab(ui, index, &server),
        }
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn mod_lists_load_from_every_format() {
        let saved = r#"[{"Id":"927090","Name":"Winter"},{"id":5,"name":"Old"}]"#;
        assert_eq!(
            parse_mod_list(Path::new("a.mods"), saved).unwrap(),
            [(927090, "Winter".to_string()), (5, "Old".to_string())]
        );
        assert_eq!(
            parse_mod_list(Path::new("a.CSV"), "1, 2,").unwrap(),
            [(1, "Imported Mod 0".to_string()), (2, "Imported Mod 1".to_string())]
        );
        assert!(parse_mod_list(Path::new("a.csv"), "1,x").is_none());
        assert!(parse_mod_list(Path::new("a.mods"), "not a list").is_none());
    }

    #[test]
    fn the_exported_quoted_csv_table_can_be_imported() {
        let name = "Creature, \"Large\"\nVariant";
        let rows = [ModRow {
            id: 987,
            name: name.into(),
            on: false,
            passive: false,
            dev: false,
            updated: String::new(),
            link: String::new(),
        }];
        let csv = list_text(&rows, CopyAs::Table);
        assert_eq!(parse_mod_list(Path::new("mods.csv"), &csv), Some(vec![(987, name.into())]));
        assert_eq!(
            parse_mod_list(Path::new("mods.csv"), "\u{feff}Mod ID,Mod Name\r\n42,Other\r\n"),
            Some(vec![(42, "Other".into())])
        );
        assert!(parse_mod_list(Path::new("mods.csv"), "\"Mod ID\",Name\n\"20,Missing close").is_none());
        assert!(parse_mod_list(Path::new("mods.csv"), "Mod ID,Name\n42").is_none());
        assert_eq!(
            parse_mod_list(Path::new("mods.csv"), "10\n20\r\n")
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            [10, 20]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_actions_have_plain_names_and_keep_their_disabled_states() {
        use super::super::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let render = |app: &mut App| {
            let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
            for (_, name, ..) in &drawn.nodes {
                assert!(!name.chars().any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c)), "icon in {name:?}");
            }
            drawn
        };

        let empty = render(&mut app);
        assert!(empty.named("Add mod").unwrap().2);
        assert!(empty.named("Check for updates").is_none());

        app.preview_mod_updates();
        app.views.borrow_mut().1.clear();
        app.mods.add_id = "99".into();
        let installed = render(&mut app);
        assert!(!installed.named("Add mod").unwrap().2);
        assert!(!installed.named("Check for updates").unwrap().2);
        let (_check, rx) = mpsc::channel();
        app.mods.checking = Some(rx);
        assert!(render(&mut app).named("Checking...").unwrap().2);

        app.preview_mod_browse();
        app.mods.query.excluded.push(11);
        app.mods.pagination.total = 100;
        let results = render(&mut app);
        assert_eq!(results.named("Favourite: Sample structures").unwrap().0, egui::Role::CheckBox);
        for name in ["Favourites 0", "Remove filter Structures", "Remove filter Not Creatures", "Next"] {
            assert!(!results.named(name).unwrap_or_else(|| panic!("missing {name}")).2);
        }
        assert!(results.named("Previous").unwrap().2);
        app.mods.query.page = 1;
        assert!(!render(&mut app).named("Previous").unwrap().2);
        let (_search, rx) = mpsc::channel();
        app.mods.searching = Some(rx);
        let busy = render(&mut app);
        assert!(busy.named("Previous").unwrap().2);
        assert!(busy.named("Next").unwrap().2);
    }

    /// What each kind of result row offers (named left to right, and greyed or not), and what a click on each asks for.
    #[test]
    fn both_kinds_of_result_row_offer_their_buttons() {
        use super::super::tests::{click_named, draw_headless, test_app, TALL};
        let mut found: ModInfo = serde_json::from_value(serde_json::json!({ "id": 42, "name": "Sample", "downloadCount": 1200.0, "links": { "websiteUrl": "https://www.curseforge.com/x" } })).unwrap();
        let row = |app: &App, ui: &mut Ui, found: &ModInfo, card: bool, added: bool, starred: bool, acts: &mut BrowseActs| {
            if card {
                app.result_card(ui, found, added, starred, acts)
            } else {
                app.result_line(ui, found, added, starred, acts)
            }
        };
        let mut seen = Vec::new();
        for (card, link) in [(true, true), (true, false), (false, true)] {
            found.links.website = link.then(|| "https://www.curseforge.com/x".into());
            for (added, starred, locked) in [
                (false, false, false),
                (true, true, false),
                (false, false, true),
                (true, false, true),
            ] {
                let ctx = egui::Context::default();
                let mut app = test_app(&ctx);
                app.locked = locked;
                let mut acts = BrowseActs {
                    add: None,
                    remove: None,
                    star: None,
                    details: None,
                };
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                    row(&app, ui, &found, card, added, starred, &mut acts)
                });
                let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                    row(&app, ui, &found, card, added, starred, &mut acts)
                });
                let mut buttons: Vec<_> = drawn
                    .nodes
                    .iter()
                    .filter(|n| matches!(n.0, egui::accesskit::Role::Button | egui::accesskit::Role::CheckBox))
                    .collect();
                buttons.sort_by(|a, b| a.3.unwrap().min.x.total_cmp(&b.3.unwrap().min.x));
                let buttons: Vec<String> = buttons
                    .iter()
                    .map(|n| format!("{}{}", n.1, if n.2 { " (off)" } else { "" }))
                    .collect();
                seen.push(format!(
                    "{card} {link} {added} {locked}: {} | {}",
                    buttons.join(", "),
                    drawn.text.lines().filter(|l| l.contains("Added")).count()
                ));
                if added || locked {
                    continue;
                }
                for (name, want) in [("Add", "add 42"), ("Details", "details 42"), ("Favourite: Sample", "star 42")] {
                    acts = BrowseActs {
                        add: None,
                        remove: None,
                        star: None,
                        details: None,
                    };
                    click_named(&ctx, TALL, name, &mut |ui| row(&app, ui, &found, card, added, starred, &mut acts));
                    let asked: Vec<String> = [
                        acts.add.as_ref().map(|(id, _)| format!("add {id}")),
                        acts.remove.map(|id| format!("remove {id}")),
                        acts.star.map(|id| format!("star {id}")),
                        acts.details.as_ref().map(|m| format!("details {}", m.id)),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    assert_eq!(asked, [want], "{name}, card: {card}");
                }
            }
        }
        assert_eq!(
            seen,
            [
                "true true false false: Favourite: Sample, View, Details, Add | 0",
                "true true true false: Favourite: Sample, View, Details, Remove | 1",
                "true true false true: Favourite: Sample, View, Details, Add (off) | 0",
                "true true true true: Favourite: Sample, View, Details, Remove (off) | 1",
                "true false false false: Favourite: Sample, Details, Add | 0",
                "true false true false: Favourite: Sample, Details, Remove | 1",
                "true false false true: Favourite: Sample, Details, Add (off) | 0",
                "true false true true: Favourite: Sample, Details, Remove (off) | 1",
                "false true false false: Favourite: Sample, Details, Add | 0",
                "false true true false: Favourite: Sample, Details, Remove | 1",
                "false true false true: Favourite: Sample, Details, Add (off) | 0",
                "false true true true: Favourite: Sample, Details, Remove (off) | 1",
            ]
        );
    }

    #[test]
    fn a_completed_folder_import_waits_for_its_server_and_does_not_replace_a_dialog() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let (one, two) = (app.engine.server(0).unwrap().endpoint, app.engine.server(1).unwrap().endpoint);
        let (tx, rx) = mpsc::channel();
        assert!(tx
            .send(Ok(ModImportPreview {
                list: vec![(42, "Sample".into())],
                marks: Default::default(),
                source: Some("mods".into())
            }))
            .is_ok());
        app.mods.importing = Some((one.clone(), rx));
        app.mods.new_server();
        app.mods.leave();
        app.receive_mod_import(1, &two);
        assert!(app.dialog.is_none());
        app.dialog = Some(Dialog::ConfirmClose);
        app.receive_mod_import(0, &one);
        assert!(matches!(app.dialog, Some(Dialog::ConfirmClose)));
        app.dialog = None;
        app.receive_mod_import(0, &one);
        assert!(
            matches!(app.dialog, Some(Dialog::ImportMods { index: 0, ref endpoint, ref list, source: Some(_), .. })
            if endpoint == &one && list[0].0 == 42)
        );
        assert!(app.mods.importing.is_none());
    }

    #[test]
    fn a_disconnected_mod_import_clears_pending_and_reports_failure() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        let (tx, rx) = mpsc::channel();
        drop(tx);
        app.mods.importing = Some((endpoint.clone(), rx));
        app.receive_mod_import(0, &endpoint);
        assert!(app.mods.importing.is_none() && app.dialog.is_none());
        let toasts = crate::engine::lock(&app.engine.toasts);
        assert!(toasts
            .iter()
            .any(|toast| toast.tone == crate::notices::Tone::Bad && toast.text.contains("mod import")));
    }

    #[test]
    fn a_disconnected_mod_search_unlocks_retry() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let (sender, rx) = mpsc::channel();
        app.mods.searching = Some(rx);
        drop(sender);
        app.receive_mod_data(&ctx);
        assert!(app.mods.searching.is_none());
        assert!(app.mods.error.contains("Try again"));
    }

    #[test]
    fn failing_parallel_lookups_leave_each_browser_view_its_own_error() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let (search, rx) = mpsc::channel();
        app.mods.searching = Some(rx);
        let (stars, rx) = mpsc::channel();
        app.mods.favourites_loading = Some(rx);
        let (categories, rx) = mpsc::channel();
        app.mods.loading_categories = Some(rx);
        app.mods.favourites_view = true;
        app.mods.history_pending = Some(("search".into(), 1));
        assert!(search.send(Err("search".into())).is_ok());
        assert!(stars.send(Err("stars".into())).is_ok());
        assert!(categories.send(Err("categories".into())).is_ok());
        app.receive_mod_data(&ctx);
        assert_eq!(app.mods.error, "search");
        assert_eq!(app.mods.favourites_error, "stars");
        assert_eq!(app.mods.categories_error, "categories");
        assert_eq!(app.mods.history_pending, Some(("search".into(), 1)));
        app.mods.favourites_asked = vec![42];
        app.mods.leave();
        assert!(app.mods.favourites_asked.is_empty());
        assert!(app.mods.history_pending.is_none());
        assert!(app.mods.error.is_empty() && app.mods.favourites_error.is_empty());
    }

    #[test]
    fn the_last_check_reads_as_plain_time() {
        assert_eq!(ago(5), "just now");
        assert_eq!(ago(125), "2 min ago");
        assert_eq!(ago(7200), "2 h ago");
    }

    #[test]
    fn late_mod_names_respect_renames_removals_and_server_changes() {
        let mut server = Server {
            endpoint: "one".into(),
            mods: vec![1, 3],
            ..Server::default()
        };
        server.mod_names.insert(1, "My pack".into());
        let names = vec![(1, "Public name".into()), (2, "Removed".into()), (3, "Found".into())];
        assert!(!fill_mod_names(&mut server, "other", names.clone()));
        assert!(fill_mod_names(&mut server, "one", names));
        assert_eq!(server.mod_names[&1], "My pack");
        assert!(!server.mod_names.contains_key(&2));
        assert_eq!(server.mod_names[&3], "Found");
    }

    #[test]
    fn only_names_nobody_chose_are_filled_in() {
        assert!(stand_in(None));
        assert!(stand_in(Some(&" ".to_string())));
        assert!(stand_in(Some(&"Imported Mod 3".to_string())));
        assert!(!stand_in(Some(&"My base pack".to_string())));
    }

    #[test]
    fn installed_rows_show_only_the_update_date() {
        assert_eq!(
            updated_fact("By Sam  |  Updated Mar 04, 2026  |  1.5k downloads"),
            Some("Updated Mar 04, 2026")
        );
        assert_eq!(updated_fact("By Sam"), None);
    }

    #[test]
    fn next_start_eligibility_requires_fetching_a_loaded_mod_with_a_new_full_release() {
        let check = |restart_eligible| ModCheck {
            freshness: Freshness::UpdateReady,
            restart_eligible,
            name: None,
            facts: String::new(),
            summary: String::new(),
            website: None,
            picture: None,
        };
        let checks = [
            (1, check(true)),
            (2, check(true)),
            (3, check(false)),
            (4, check(true)),
            (5, check(true)),
        ]
        .into();
        let mut server = Server {
            mods: vec![1, 2, 3, 4, 5],
            disabled_mods: vec![5],
            extra_args: "-mods=1,3,4-dev".into(),
            ..Server::default()
        };
        assert_eq!(
            next_start_updates(&server, &checks),
            (1, true),
            "custom list excluded 2, beta-only 3, dev 4 and disabled 5"
        );
        server.extra_args.push_str(" -AutoManagedMods=false");
        assert_eq!(next_start_updates(&server, &checks), (0, false));
    }

    #[test]
    fn browsing_many_pages_frees_old_pictures() {
        let (mut pictures, mut asked) = (HashMap::new(), HashSet::new());
        for page in 0..50u64 {
            let shown: HashSet<u64> = (page * 48..page * 48 + 48).collect();
            forget_unshown(&mut pictures, &mut asked, &shown);
            for id in &shown {
                asked.insert(*id);
                pictures.insert(*id, ());
            }
            assert!(pictures.len() <= 48 && asked.len() <= 48, "only the page on screen is held");
        }
        let last: HashSet<u64> = pictures.keys().copied().collect();
        forget_unshown(&mut pictures, &mut asked, &last);
        assert!(last.iter().all(|id| pictures.contains_key(id)), "what is on screen stays");
    }

    /// Paging on and on through the browser must not keep more each page: old pages' pictures, late
    /// pictures and whatever egui keeps per card all have to go.
    #[test]
    fn paging_through_the_browser_holds_steady() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.view = View::Server(0);
        app.open_page(Page::Mods);
        app.tab = 1;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let draw = |app: &mut App| {
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| app.draw(ui)).textures_delta.clear();
            }
        };
        let mut settled = 0;
        for page in 0..60u64 {
            let text = |i: u64| serde_json::json!({"id": page * 48 + i, "name": format!("Mod {page}-{i}"), "summary": "A mod summary long enough to wrap onto a second line of the card."});
            app.mods.results = Arc::new((0..48).map(|i| serde_json::from_value(text(i)).unwrap()).collect());
            app.mods.searched = true;
            app.mods.pictures_for = PictureView::None;
            draw(&mut app);
            for found in app.mods.results.iter() {
                app.mods.pictures_asked.insert(found.id);
                app.mods.picture_tx.send((found.id, 128, 128, vec![200; 128 * 128 * 4])).unwrap();
            }
            // Late pictures from the page before.
            for id in page.saturating_sub(1) * 48..page * 48 {
                app.mods.picture_tx.send((id, 128, 128, vec![200; 128 * 128 * 4])).unwrap();
            }
            draw(&mut app);
            assert!(
                app.mods.pictures.len() <= 48,
                "page {page} holds {} pictures",
                app.mods.pictures.len()
            );
            if page == 20 {
                settled = crate::ui::tests::held_now();
            }
        }
        let grown = crate::ui::tests::held_now() - settled;
        assert!(grown < 512 << 10, "paging 40 more pages kept {} KB more", grown >> 10);
        assert!(
            app.give_back_at.is_none_or(|(_, trim)| !trim),
            "paging on the page mustn't trim, which costs CPU"
        );
        // Leaving frees it all and trims the working set, so Task Manager shows memory go back down.
        app.view = View::Home;
        draw(&mut app);
        assert!(app.mods.pictures.is_empty() && app.mods.results.is_empty());
        assert!(
            matches!(app.give_back_at, Some((_, true))),
            "leaving the page must trim the working set"
        );
    }

    use crate::ui::tests::{click_named, confirm_named, dialog_frames, draw_headless, test_app, TALL};

    #[test]
    fn the_mod_table_brings_back_which_mods_were_off_passive_and_dev() {
        let row = |id: u64, on, passive, dev| ModRow {
            id,
            name: format!("Mod {id}"),
            on,
            passive,
            dev,
            updated: String::new(),
            link: String::new(),
        };
        let dir = crate::paths::own_dir("mod-table");
        let file = dir.join("list.csv");
        std::fs::write(
            &file,
            list_text(
                &[
                    row(1, true, false, false),
                    row(2, false, false, false),
                    row(3, true, true, false),
                    row(4, true, false, true),
                ],
                CopyAs::Table,
            ),
        )
        .unwrap();
        for replace in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let endpoint = {
                let server = &mut app.engine.config().servers[0];
                (server.mods, server.disabled_mods) = (vec![1, 9], vec![1, 9]);
                server.endpoint.clone()
            };
            let (list, marks) = read_mod_list_file(&file).unwrap();
            app.dialog = Some(Dialog::ImportMods {
                index: 0,
                endpoint,
                list,
                marks,
                source: None,
                with_files: false,
            });
            let said = dialog_frames(&ctx, &mut app).text;
            assert!(said.contains("1 off, 1 passive, 1 in dev mode"), "{said}");
            if replace {
                let (said, again) = confirm_named(&ctx, &mut app, "Replace the list");
                assert!(said.contains("Replacing removes 1 mod"), "{said}");
                assert_eq!(again.as_deref(), Some("Replace, and remove 1 mod"), "one slip replaces nothing");
            } else {
                click_named(&ctx, TALL, "Add to the list", &mut |ui| app.show_dialog(ui.ctx()));
            }
            let endpoint = app.engine.server(0).unwrap().endpoint;
            let deadline = Instant::now() + Duration::from_secs(60);
            while app.engine.mod_import_progress(&endpoint).is_some() {
                assert!(Instant::now() < deadline, "mod import didn't finish");
                std::thread::yield_now();
            }
            let server = app.engine.server(0).unwrap();
            let off = if replace { vec![2] } else { vec![1, 9, 2] };
            assert_eq!(
                (server.disabled_mods, server.passive_mods, server.dev_mods),
                (off, vec![3], vec![4]),
                "replace: {replace}"
            );
        }
        // A mark that can't be read never turns a mod on.
        std::fs::write(&file, "Mod ID,Mod Name,Enabled\n5,Five,maybe\n").unwrap();
        assert!(read_mod_list_file(&file).is_none());
        std::fs::write(&file, "Mod ID,Mod Name\n5,Five\n").unwrap();
        assert_eq!(read_mod_list_file(&file).unwrap().1, mods::ModMarks::default());
    }

    #[test]
    fn saving_mod_files_never_redraws_on_every_frame() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let job = Arc::new(mods::DownloadJob::default());
        app.mods.download = Some((job.clone(), "out".into()));
        for total in [0, 10] {
            job.total.store(total, std::sync::atomic::Ordering::Relaxed);
            let mut delay = Duration::ZERO;
            for frame in 0..40 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, TALL)),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| app.mods_page(ui, 0));
                output.textures_delta.clear();
                // A background read that ends may ask for one frame at once, so no single frame decides.
                if frame >= 20 {
                    delay = delay.max(output.viewport_output[&egui::ViewportId::ROOT].repaint_delay);
                }
            }
            assert!(
                delay >= Duration::from_millis(200),
                "with {total} files it asked to be drawn again after {delay:?}"
            );
        }
    }

    #[test]
    fn a_new_order_does_not_measure_the_folder_again() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].mods = vec![1, 2, 3];
        let measure = |app: &mut App| {
            let server = app.engine.server(0).unwrap();
            app.mods.sizing = None;
            app.measure_sizes(0, &server, &egui::Context::default());
            app.mods.sizing.is_some()
        };
        assert!(measure(&mut app));
        app.engine.config().servers[0].mods = vec![3, 1, 2];
        assert!(!measure(&mut app), "the same mods in another order");
        app.engine.config().servers[0].mods = vec![3, 1, 2, 4];
        assert!(measure(&mut app), "a mod more");
    }

    #[test]
    fn the_launch_line_is_built_once_for_each_copy_of_the_settings() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].auto_managed_mods = true;
        let view = app.view_of(0).unwrap();
        // Other tests edit their own engines and advance the process-wide counter.
        // Exercise the cache hit at the same generation, then test a real edit below.
        let generation = app.views.borrow().0;
        assert!(
            Arc::ptr_eq(&view, &app.view_at_generation(0, generation).unwrap()),
            "nothing changed, so nothing is copied"
        );
        assert!(app.mods.fetches(&view));
        app.engine.config().servers[0].auto_managed_mods = false;
        let view = app.view_of(0).unwrap();
        assert!(!app.mods.fetches(&view), "a change is seen");
    }

    #[test]
    fn an_exported_list_keeps_its_marks_too() {
        let server = Server {
            mods: vec![1, 2, 3, 4],
            disabled_mods: vec![2],
            passive_mods: vec![3],
            dev_mods: vec![4],
            ..Server::default()
        };
        let dir = crate::paths::own_dir("mod-list");
        let file = dir.join("list.mods");
        std::fs::write(&file, serde_json::to_vec(&saved_list(&server)).unwrap()).unwrap();
        let (list, marks) = read_mod_list_file(&file).unwrap();
        assert_eq!(list.iter().map(|(id, _)| *id).collect::<Vec<_>>(), server.mods);
        assert_eq!(marks, mods::ModMarks::of(&server));
        assert_eq!(
            saved_list(&Server {
                mods: vec![1],
                ..Server::default()
            })[0]
                .as_object()
                .unwrap()
                .len(),
            2,
            "an ordinary mod is saved as before"
        );
    }

    #[test]
    fn disk_search_failure_is_not_a_successful_empty_scan() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut server = app.engine.server(0).unwrap();
        server.folder.clear();
        assert!(mods::found_on_disk(&server).unwrap_err().contains("install folder"));
        let dir = crate::paths::own_dir("missing-mods-folder");
        server.folder = dir.to_string_lossy().into_owned();
        let failure = mods::found_on_disk(&server).unwrap_err();
        app.mods.begin_disk_search(&server).send(Err(failure.clone())).unwrap();
        app.receive_found_mods();
        assert!(app.mods.finding.is_none());
        assert!(app.engine.mod_import_progress(&server.endpoint).is_none());
        assert!(crate::engine::lock(&app.engine.toasts).iter().any(|toast| toast.text == failure));
    }

    #[test]
    fn looking_for_mods_on_disk_and_writing_a_list_are_not_done_by_the_window() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let dir = crate::paths::own_dir("mods-on-disk");
        app.engine.config().servers[0].folder = dir.to_string_lossy().into_owned();
        let server = app.engine.server(0).unwrap();
        std::fs::create_dir_all(server.mods_dir()).unwrap();
        click_named(&ctx, TALL, "Find mods on disk", &mut |ui| {
            // Whatever the worker finds waits for the page.
            app.mods_menu(ui, 0, &server);
        });
        assert!(
            app.mods.finding.as_ref().is_some_and(|search| search.endpoint == server.endpoint),
            "handed to a worker"
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while (app.mods.finding.is_some() || app.engine.mod_import_progress(&server.endpoint).is_some()) && Instant::now() < deadline {
            app.receive_found_mods();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(crate::engine::lock(&app.engine.toasts)
            .iter()
            .any(|toast| toast.text.contains("Found 0 mods")));
        let (answer, drive) = mpsc::channel::<()>();
        let began = Instant::now();
        app.write_list(
            std::env::temp_dir().join(format!("hub-slow-list-{}", std::process::id())),
            move || {
                let _ = drive.recv_timeout(Duration::from_secs(6));
                Err(std::io::Error::other("no drive"))
            },
        );
        assert!(began.elapsed() < Duration::from_secs(4), "the window waited for the drive");
        answer.send(()).unwrap();
        // The undo's age is looked up the same way.
        app.dialog = Some(Dialog::UndoRestore {
            index: 0,
            endpoint: server.endpoint.clone(),
        });
        let first = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx())).text;
        let shown = dialog_frames(&ctx, &mut app).text;
        assert!(
            first.contains("being looked up") || shown.contains("being looked up") || shown.contains("at an unknown time"),
            "first={first:?} shown={shown:?}"
        );
    }

    #[test]
    fn a_change_to_the_collections_waits_for_the_one_before_it() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let before = crate::engine::lock(&COLLECTIONS_TURN);
        app.read_collections(&ctx, None);
        let read = app.mods.collections_loading.take().unwrap();
        assert!(
            read.recv_timeout(Duration::from_millis(300)).is_err(),
            "read while an earlier change was still being made"
        );
        drop(before);
        assert!(read.recv_timeout(Duration::from_secs(10)).is_ok());
    }

    #[test]
    fn a_move_on_a_list_that_has_changed_moves_nothing() {
        let mut list = vec![1, 2, 3];
        swap_mods(&mut list, 1, 3);
        assert_eq!(list, [3, 2, 1]);
        load_at_end(&mut list, 1, true);
        load_at_end(&mut list, 3, false);
        assert_eq!(list, [1, 2, 3]);
        for mut gone in [vec![], vec![7]] {
            let was = gone.clone();
            swap_mods(&mut gone, 1, 3);
            load_at_end(&mut gone, 1, true);
            load_at_end(&mut gone, 3, false);
            assert_eq!(gone, was);
        }
    }

    #[test]
    fn saving_mod_files_can_be_put_out_of_the_way() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let job = Arc::new(mods::DownloadJob::default());
        job.total.store(80, std::sync::atomic::Ordering::Relaxed);
        job.done.store(12, std::sync::atomic::Ordering::Relaxed);
        app.mods.download = Some((job.clone(), "out".into()));
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        }
        let drawn = click_named(&ctx, TALL, "Hide", &mut |ui| app.mods_page(ui, 0));
        assert!(
            drawn.text.contains("Saving mod files: 12 of 80") && !drawn.text.contains("Saving to"),
            "{}",
            drawn.text
        );
        assert!(!job.cancel.load(std::sync::atomic::Ordering::Relaxed), "it carries on");
        click_named(&ctx, TALL, "Show", &mut |ui| app.mods_page(ui, 0));
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        }
        click_named(&ctx, TALL, "Close", &mut |ui| app.mods_page(ui, 0));
        assert!(app.mods.download_hidden && app.mods.download.is_some());
        assert!(!job.cancel.load(std::sync::atomic::Ordering::Relaxed), "closing hides the download");
        *crate::engine::lock(&job.outcome) = Some(mods::DownloadOutcome {
            saved: 80,
            ..Default::default()
        });
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        }
        assert!(
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0))
                .text
                .contains("Saved 80 files"),
            "the result is shown"
        );
    }

    #[test]
    fn closing_the_remove_mods_prompt_keeps_the_list_and_selection() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].mods = vec![42];
        let server = app.engine.server(0).unwrap();
        app.mods.picked.insert(42);
        app.mods.removing_picked = true;
        let mut draw = |ui: &mut Ui| app.bulk_windows(ui.ctx(), 0, &server);
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        }
        click_named(&ctx, TALL, "Close", &mut draw);
        assert!(!app.mods.removing_picked);
        assert!(app.mods.picked.contains(&42));
        assert_eq!(app.engine.server(0).unwrap().mods, [42]);
    }

    #[test]
    fn escape_closes_only_the_pop_up_on_top_of_sync() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let source = app.engine.server(0).unwrap().endpoint;
        let target = app.engine.server(1).unwrap().endpoint;
        app.mods.sync = Some(SyncMods {
            source,
            targets: vec![target.clone()],
            replace: false,
            sure: false,
        });
        app.dialog = Some(Dialog::DeleteCache);
        let mut both = |ui: &mut Ui| {
            app.mods_page(ui, 0);
            app.show_dialog(ui.ctx());
        };
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut both);
        }
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        draw_headless(&ctx, TALL, vec![escape.clone()], &mut both);
        assert!(
            app.dialog.is_none() && app.mods.sync.as_ref().is_some_and(|sync| sync.targets == [target]),
            "the ticked servers are kept"
        );
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        }
        draw_headless(&ctx, TALL, vec![escape], &mut |ui| app.mods_page(ui, 0));
        assert!(app.mods.sync.is_none(), "on top, it closes");
    }

    #[test]
    fn ui212_a_mod_row_names_its_tick_and_has_its_menu_on_a_button() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        {
            let server = &mut app.engine.config().servers[0];
            server.mods = vec![1, 2];
            server.mod_names = [(1, "Big dinos".to_string()), (2, "More stone".to_string())].into();
        }
        app.tab = 0;
        app.mods.picking = true;
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        assert!(drawn.named("Pick Big dinos").is_some() && drawn.named("Pick More stone").is_some());
        click_named(&ctx, TALL, "More for Big dinos", &mut |ui| app.mods_page(ui, 0));
        click_named(&ctx, TALL, "Load last", &mut |ui| app.mods_page(ui, 0));
        assert_eq!(app.engine.server(0).unwrap().mods, [2, 1]);
        let starred = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| drop(star_button(ui, true, "Big dinos")));
        assert!(starred.named("Favourite: Big dinos").is_some());
    }

    #[test]
    fn a_long_installed_list_lays_out_only_what_is_on_screen() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.view = View::Server(0);
        app.open_page(Page::Mods);
        app.tab = 0;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let shapes = |app: &mut App, ctx: &egui::Context| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw(ui));
            output.textures_delta.clear();
            output.shapes.len()
        };
        let set = |app: &mut App, count: u64| {
            if let Some(server) = app.engine.config().servers.first_mut() {
                server.mods = (1..=count).collect();
            }
        };
        set(&mut app, 12);
        shapes(&mut app, &ctx);
        let few = shapes(&mut app, &ctx);
        set(&mut app, 3000);
        shapes(&mut app, &ctx);
        let many = shapes(&mut app, &ctx);
        assert!(
            app.mods.row_stride.is_some_and(|s| s > 0.0),
            "the row spacing is learnt from the rows drawn"
        );
        assert!(
            many < few * 6,
            "3000 mods drew {many} shapes against {few} for 12, so rows off screen are laid out too"
        );
    }

    #[test]
    fn skipped_rows_take_the_height_they_were_drawn_at() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.view = View::Server(0);
        app.open_page(Page::Mods);
        app.tab = 0;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let draw = |app: &mut App| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.draw(ui),
            );
            output.textures_delta.clear();
        };
        let set = |app: &mut App, count: u64| app.engine.config().servers[0].mods = (1..=count).collect();
        set(&mut app, 3000);
        draw(&mut app);
        draw(&mut app);
        assert!(app.mods.row_heights.contains_key(&1), "a row on screen is measured");
        assert!(
            !app.mods.row_heights.contains_key(&3000) && app.mods.row_heights.len() < 200,
            "a row far off screen isn't laid out"
        );
        // A row that was once taller keeps its measure while it is off screen, rather than the common one.
        app.mods.row_heights.insert(3000, 500.0);
        draw(&mut app);
        assert_eq!(app.mods.row_heights.get(&3000), Some(&500.0));
        // Mods that are gone are forgotten.
        set(&mut app, 5);
        draw(&mut app);
        assert!(app.mods.row_heights.keys().all(|id| *id <= 5));
    }

    #[test]
    fn leaving_the_mods_page_frees_pictures_and_results() {
        let mut state = ModsState::default();
        let found: ModInfo = serde_json::from_str(r#"{"id":1,"name":"A"}"#).unwrap();
        state.results = Arc::new(vec![found; 48]);
        state.pictures_asked.extend(0..48);
        state.pictures_for = PictureView::Results;
        state.searched = true;
        state.query.page = 3;
        state.picture_tx.send((1, 1, 1, vec![0; 4])).unwrap();
        state.leave();
        assert_eq!(state.query.page, 0, "a new visit starts on the first page");
        assert!(state.results.is_empty() && state.pictures.is_empty() && state.pictures_asked.is_empty());
        assert!(state.picture_rx.try_recv().is_err(), "late pictures are dropped too");
        assert!(!state.searched, "coming back searches again");
    }

    #[test]
    fn pictures_keep_their_shape() {
        assert_eq!(zoomed(egui::Vec2::new(128.0, 64.0), 128.0), egui::Vec2::new(128.0, 64.0));
        assert_eq!(zoomed(egui::Vec2::new(50.0, 100.0), 128.0), egui::Vec2::new(64.0, 128.0));
        assert_eq!(zoomed(egui::Vec2::ZERO, 128.0), egui::Vec2::splat(128.0));
    }

    #[test]
    fn clipboard_formats_include_the_requested_columns() {
        let rows = [
            ModRow {
                id: 7,
                name: "Say \"hi\"".into(),
                on: true,
                passive: true,
                dev: false,
                updated: "Mar 04, 2026".into(),
                link: "https://x/7".into(),
            },
            ModRow {
                id: 9,
                name: "Nine".into(),
                on: false,
                passive: false,
                dev: true,
                updated: String::new(),
                link: String::new(),
            },
        ];
        assert_eq!(list_text(&rows, CopyAs::Names), "Say \"hi\"\nNine");
        assert_eq!(list_text(&rows, CopyAs::Ids), "7\n9");
        assert_eq!(list_text(&rows, CopyAs::Links), "https://x/7\n");
        assert_eq!(list_text(&rows, CopyAs::Table), "\"Mod Name\",\"Mod ID\",\"Enabled\",\"Passive\",\"Dev Mode\",\"Last Updated\",\"Link\"\n\"Say \"\"hi\"\"\",\"7\",\"True\",\"True\",\"False\",\"Mar 04, 2026\",\"https://x/7\"\n\"Nine\",\"9\",\"False\",\"False\",\"True\",\"\",\"\"\n");
    }

    #[test]
    fn load_first_and_last_keep_the_rest_in_order() {
        let mut mods = vec![1, 2, 3, 4];
        mods[..=2].rotate_right(1);
        assert_eq!(mods, [3, 1, 2, 4]);
        mods[0..].rotate_left(1);
        assert_eq!(mods, [1, 2, 4, 3]);
    }

    #[test]
    fn bulk_toasts_say_what_changed() {
        assert_eq!(bulk_text(mods::Bulk::Off, 1), "Turned off 1 mod");
        assert_eq!(bulk_text(mods::Bulk::Remove, 3), "Removed 3 mods");
        assert_eq!(bulk_text(mods::Bulk::Passive, 2), "Made 2 mods passive");
    }

    #[test]
    fn paging_keeps_the_words_that_were_searched() {
        let mut state = ModsState::default();
        state.query.term = "walls".to_string();
        state.query.sort = 2;
        state.term_sent = "walls".to_string();
        state.query.term = "walls and doors, typed since".to_string();
        let next = state.page_query(3);
        assert_eq!((next.term.as_str(), next.page, next.sort), ("walls", 3, 2));
    }

    #[test]
    fn empty_server_offers_copy_mods_from_another_server() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.tab = 0;

        // When no other server has mods, the empty card does not show the copy button.
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 1));
        assert!(drawn.named("Copy from another server...").is_none());
        assert!(drawn.named("Copy from server...").is_none());

        // Once another server has mods, both the empty card and toolbar offer Copy mods.
        let source = {
            let mut config = app.engine.config();
            config.servers[0].mods = vec![700, 701];
            config.servers[0].endpoint.clone()
        };
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 1));
        assert!(drawn.named("Copy from another server...").is_some_and(|n| !n.2));
        assert!(drawn.named("Copy from server...").is_some_and(|n| !n.2));

        click_named(&ctx, TALL, "Copy from another server...", &mut |ui| app.mods_page(ui, 1));
        assert!(matches!(
            &app.dialog,
            Some(Dialog::CopyMods { index: 1, from: Some(from), .. }) if from == &source
        ));
    }

    #[test]
    fn several_mod_ids_can_be_typed_at_once() {
        assert_eq!(parse_ids("928793\r\n929420\n928793"), Some(vec![928793, 929420]));
        assert_eq!(parse_ids(" 928793, 929420 ,928793,"), Some(vec![928793, 929420]));
        assert_eq!(parse_ids("12"), Some(vec![12]));
        assert_eq!(parse_ids("12, abc"), None);
        assert_eq!(parse_ids("0"), None);
        assert_eq!(parse_ids(" , "), None);
    }

    #[test]
    fn remote_mod_sync_checks_only_list_drafts_on_the_affected_servers() {
        let (app, _commands) = crate::ui::client::live_host(&["modUpdate"], serde_json::json!({}));
        let remote = &app.client.as_ref().unwrap().session.view;
        let mut pick = SyncMods {
            source: "two".into(),
            targets: vec!["one".into()],
            replace: true,
            sure: false,
        };
        assert!(app.mod_sync_refusal(&pick).is_none());
        assert!(crate::remote_host::lock(remote).set_draft("one", "mods", "restart_on_mod_update", serde_json::json!(true)));
        assert!(app.mod_sync_refusal(&pick).is_none());
        assert!(crate::remote_host::lock(remote).set_draft("one", "mods", "mods", serde_json::json!([12])));
        assert!(app.mod_sync_refusal(&pick).is_some());
        pick.targets.clear();
        assert!(app.mod_sync_refusal(&pick).is_none());
        pick.source = "one".into();
        assert!(app.mod_sync_refusal(&pick).is_some());
    }

    #[test]
    fn switching_servers_clears_collection_taken_and_sync_prunes_locked_targets() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let (_tx1, rx1) = mpsc::channel::<bool>();
        app.mods.collection_taken = Some(rx1);
        app.mods.new_server();
        assert!(app.mods.collection_taken.is_none());

        let (_tx2, rx2) = mpsc::channel::<bool>();
        app.mods.collection_taken = Some(rx2);
        app.mods.leave();
        assert!(app.mods.collection_taken.is_none());

        // Locked target in sync modal is pruned and confirmation reset.
        let src = app.engine.server(0).unwrap().endpoint;
        let dst = app.engine.server(1).unwrap().endpoint;
        app.engine.live()[1].state = crate::engine::State::Busy;
        app.mods.sync = Some(SyncMods {
            source: src,
            targets: vec![dst, "removed".into()],
            replace: true,
            sure: true,
        });
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.sync_window(ui.ctx(), 0));
        let pick = app.mods.sync.as_ref().expect("sync modal stays open");
        assert!(pick.targets.is_empty(), "locked and removed targets must be pruned");
        assert!(!pick.sure, "pruning targets must reset replace confirmation");
    }

    #[test]
    fn bulk_remove_modal_respects_lock_and_hides_when_empty() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.engine.config().servers[0].mods = vec![928793];
        app.mods.picked.insert(928793);
        app.mods.removing_picked = true;
        // As if CurseForge was asked already, so the page doesn't ask it from a test.
        app.mods.asked.insert(928793);
        app.mods.checked_at = Some(Instant::now());
        app.locked = true;
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        assert!(
            drawn.named("Remove").is_some_and(|n| n.2),
            "Remove button in bulk modal must be disabled while locked"
        );
        // Empty picked set auto-closes modal without rendering empty dialog.
        app.mods.picked.clear();
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        assert!(
            !app.mods.removing_picked && !drawn.text.contains("They come off this server's list"),
            "empty picked set must close bulk remove modal"
        );
    }

    #[test]
    fn mods_search_links_to_server_plugins() {
        use super::super::tests::{click_named, draw_headless, test_app, TALL};

        for term in ["ArkShop", "arkapi", "permissions", "plugin", "server api", "api", "dll"] {
            assert!(looks_like_plugin_query(term), "expected {term} to match plugin query");
        }
        for term in ["", "rapid", "Primal Fear", "Structures Plus"] {
            assert!(!looks_like_plugin_query(term), "did not expect {term} to match plugin query");
        }

        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.page = Page::Mods;
        app.tab = 1;
        app.mods.searched = true;

        let browse = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        assert!(browse.text.contains("Looking for ArkAPI plugins?"));
        click_named(&ctx, TALL, "Open Server plugins", &mut |ui| app.mods_page(ui, 0));
        assert!(app.page == Page::ServerApi);
        assert_eq!(app.tab, 0);

        app.page = Page::Mods;
        app.tab = 1;
        app.mods.query.term = "ArkShop".into();
        let prompt = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.mods_page(ui, 0));
        assert!(prompt
            .text
            .contains("ArkAPI server plugins are managed separately from CurseForge game mods."));
        click_named(&ctx, TALL, "Open Server plugins", &mut |ui| app.mods_page(ui, 0));
        assert!(app.page == Page::ServerApi);
        assert_eq!(app.tab, 0);
    }
}
