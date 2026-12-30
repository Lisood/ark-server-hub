//! Which automatic backups may go. The limits, the page, the notices and the room a new backup needs all read a folder here.
use super::*;
use crate::config::{SeenWorld, WorldMark};
use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock, Mutex};

/// A world under this size is no evidence of a loss: no map's save is this small.
pub(super) const WORLD_FLOOR: u64 = 1 << 20;
/// How long everything from before a world shrank stays. After it, only the newest from before it does.
const HELD_DAYS: i64 = 30;
/// The time the limits go by.
fn now() -> DateTime<Local> {
    #[cfg(test)]
    if let Some(now) = CLOCK.get() {
        return now;
    }
    Local::now()
}

#[cfg(test)]
thread_local! {
    /// Stands in for the PC's clock in a test.
    pub(super) static CLOCK: std::cell::Cell<Option<DateTime<Local>>> = const { std::cell::Cell::new(None) };
    /// The name of a backup that another program holds just as it is read here.
    pub(crate) static UNREAD: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Backups made ahead of a game update that stay outside the limits.
pub const BEFORE_UPDATE_KEPT: usize = 3;
/// Marks such a backup on the world's own entry, where earlier versions of this app look for nothing.
const BEFORE_UPDATE: &str = "ArkServerHub backup before a game update from build=";

pub(super) fn before_update_note(build: &str) -> String {
    format!("{BEFORE_UPDATE}{build}")
}

/// `mark`, unless a clock that ran ahead made it: that one would settle every loss until its date comes.
pub fn known_mark(mark: Option<WorldMark>) -> Option<WorldMark> {
    mark.filter(|mark| mark.at <= now().timestamp() + 60)
}

/// What is known of a server's world beside its backups: how its owner last chose it, and the sizes seen as it started.
#[derive(Clone, Copy, Default)]
pub struct Known<'a> {
    pub mark: Option<WorldMark>,
    pub seen: &'a [SeenWorld],
}

impl From<Option<WorldMark>> for Known<'_> {
    fn from(mark: Option<WorldMark>) -> Self {
        Self { mark, seen: &[] }
    }
}

/// What an archive's directory tells, without unpacking anything.
struct Facts {
    /// The server that made it, as `inspect_owner` reads it.
    owner: Option<String>,
    /// Unpacked size of the world of the map in the file's name.
    world: Option<u64>,
    unpacked: u64,
    parts: BTreeSet<&'static str>,
    /// The build that was installed, when it was made ahead of a game update. Empty when that wasn't known.
    before_update: Option<String>,
}

fn read_facts(path: &Path) -> io::Result<Facts> {
    let file = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut world: Option<(usize, u64)> = None;
    let (mut unpacked, mut parts, mut before_update) = (0u64, BTreeSet::new(), None);
    let owner = inspect_owner(path, |zip| {
        parts = components(zip_names(zip)?.iter().map(AsRef::as_ref));
        for index in 0..zip.len() {
            let entry = zip.by_index_data(index)?;
            unpacked = unpacked.saturating_add(entry.size());
            let name = entry.name()?.to_lowercase();
            let Some(map) = name.strip_suffix(".ark").filter(|map| !map.contains('/')) else {
                continue;
            };
            // The longest name wins, as `Map_Event_<stamp>.zip` is a backup of `Map_Event` and may hold `Map` too.
            if file.strip_prefix(map).is_some_and(|rest| rest.starts_with('_')) && world.is_none_or(|(length, _)| map.len() > length) {
                world = Some((map.len(), entry.size()));
                before_update = entry.comment().strip_prefix(BEFORE_UPDATE).map(str::to_owned);
            }
        }
        Ok(())
    })?;
    Ok(Facts {
        owner,
        world: world.map(|(_, size)| size).filter(|size| *size > 0),
        unpacked,
        parts,
        before_update,
    })
}

/// What was read of an archive while it had this size and time.
type Remembered = HashMap<PathBuf, (u64, SystemTime, Arc<Facts>)>;
static FACTS: LazyLock<Mutex<Remembered>> = LazyLock::new(Default::default);
/// Far more than twelve servers keep. Past it everything is read once more.
const FACTS_MOST: usize = 16_384;

/// As when the app is closed and opened. For `dir` only, as other tests share the memory.
#[cfg(test)]
pub(super) fn forget_facts(dir: &Path) {
    crate::engine::lock(&FACTS).retain(|path, _| path.parent() != Some(dir));
}

/// `read_facts`, but an archive whose size and time haven't changed isn't opened again. A deletion reads the archive
/// itself. One that can't be read isn't remembered.
fn facts(path: &Path) -> io::Result<Arc<Facts>> {
    #[cfg(test)]
    if UNREAD.with_borrow(|name| name.as_ref().is_some_and(|name| path.ends_with(name))) {
        return Err(io::Error::other("in use"));
    }
    let meta = fs::metadata(path)?;
    let (size, modified) = (meta.len(), meta.modified()?);
    let known = || crate::engine::lock(&FACTS);
    if let Some((_, _, facts)) = known().get(path).filter(|(s, at, _)| *s == size && *at == modified) {
        return Ok(facts.clone());
    }
    let facts = Arc::new(read_facts(path)?);
    let mut known = known();
    if known.len() >= FACTS_MOST {
        known.clear();
    }
    known.insert(path.to_path_buf(), (size, modified, facts.clone()));
    Ok(facts)
}

/// A backup as the folder listing gives it: where it is, when it was made and its size.
type Listed = (PathBuf, DateTime<Local>, u64);

struct Item {
    path: PathBuf,
    at: DateTime<Local>,
    size: u64,
    whole: bool,
    manual: bool,
    facts: Arc<Facts>,
}

/// The backups of `map` in `dir`, newest first: whole and incomplete ones named exactly as `create` names them, that open
/// as a zip and that `owner` made. Anything else is never deleted, nor takes the place of one that may be. Those made by
/// hand only show how big the world was: a loss seen first in one of them is a loss too. No limit counts or deletes them. One dated later than now was made while the clock ran ahead, and waits for its time rather
/// than push out newer ones. `made`, the backup just made, comes first, manual or not: the clock going back an hour can
/// make it look older.
fn survey(dir: &Path, map: &str, owner: Option<&str>, made: Option<&Path>) -> Vec<Item> {
    survey_of(list_sized(dir), dir, map, owner, made)
}

/// `survey`, or an error when part of the folder, below `base`, couldn't be listed. The backup missing from it may be the
/// one that shows a loss, and without it those from before the loss look like any other.
fn survey_all(dir: &Path, base: &Path, map: &str, owner: Option<&str>, made: Option<&Path>) -> io::Result<Vec<Item>> {
    let mut failed = None;
    let found = list_sized_reporting(dir, base, |error| failed = Some(error));
    match failed {
        Some(error) => Err(error),
        None => Ok(survey_of(found, dir, map, owner, made)),
    }
}

/// `survey` of what a listing of `dir` found.
fn survey_of(found: Vec<Listed>, dir: &Path, map: &str, owner: Option<&str>, made: Option<&Path>) -> Vec<Item> {
    {
        // Archives gone from this folder needn't be remembered.
        let present: HashSet<&Path> = found.iter().map(|(there, _, _)| there.as_path()).collect();
        crate::engine::lock(&FACTS).retain(|path, _| path.parent() != Some(dir) || present.contains(path.as_path()));
    }
    // Backups made in one second are named a second apart (`rename_to_free`), so a little ahead is fine.
    let latest = now() + Duration::minutes(1);
    let part = incomplete_of(map);
    let mut items: Vec<Item> = found
        .into_iter()
        .filter_map(|(path, at, size)| {
            let newest = made == Some(path.as_path());
            let name = path.file_name()?.to_str()?;
            let own = |map: &str| own_file(name, map).is_some_and(|(_, zip)| zip);
            let whole = own(map);
            let manual = is_manual(&path);
            if !(whole || own(&part)) || (!newest && at > latest) {
                return None;
            }
            let facts = facts(&path).ok()?;
            let mine = owner.is_none_or(|owner| !owner.is_empty() && facts.owner.as_deref() == Some(owner));
            mine.then_some(Item {
                path,
                at,
                size,
                whole,
                manual,
                facts,
            })
        })
        .collect();
    if let Some(index) = items.iter().position(|item| made == Some(item.path.as_path())) {
        items[..=index].rotate_right(1);
    }
    items
}

/// A world that came back much smaller than the backup before it held.
#[derive(Clone, Debug, PartialEq)]
pub struct Shrank {
    /// The size before, and of the first smaller one, so what is said of it doesn't change with every backup.
    pub was: u64,
    pub now: u64,
    /// When that smaller backup was made, or the server started with it.
    pub since: DateTime<Local>,
    /// The size of the backups kept because of it, and whether they are down to the last from before it.
    pub kept: u64,
    pub trimmed: bool,
    /// Seen as the server started, so what was backed up since says nothing of it.
    pub at_start: bool,
    /// This app had just cleared the wild dinos, so it may well be no loss.
    pub dinos: bool,
}

impl Shrank {
    /// The newest loss there is to ask about in `seen`, for when the backup folder can't be read.
    pub fn stored(seen: &[SeenWorld]) -> Option<Self> {
        let last = seen.iter().rfind(|seen| seen.was > 0 && !seen.dinos && !month_old(seen))?;
        Some(Self::seen(last, false))
    }

    fn seen(seen: &SeenWorld, trimmed: bool) -> Self {
        Self {
            was: seen.was,
            now: seen.size,
            since: seen_at(seen),
            kept: 0,
            trimmed,
            at_start: true,
            dinos: seen.dinos,
        }
    }

    /// Whether both tell of one loss, whatever was backed up since.
    pub fn same_loss(&self, other: &Self) -> bool {
        (self.was, self.now, self.since) == (other.was, other.now, other.since)
    }
}

/// The backups the limits leave alone, and why.
#[derive(Default)]
struct Apart {
    before_update: HashSet<PathBuf>,
    held: HashSet<PathBuf>,
    small: HashSet<PathBuf>,
    shrank: Option<Shrank>,
}

impl Apart {
    fn has(&self, path: &Path) -> bool {
        self.before_update.contains(path) || self.held.contains(path)
    }
}

/// Adds the world a server just started with to those that wait to be compared with its backups.
pub fn note_seen(seen: &mut Vec<SeenWorld>, new: SeenWorld) {
    match seen.iter_mut().find(|there| there.was == 0) {
        // The smallest is the one that shows a loss.
        Some(there) if there.size <= new.size => {}
        Some(there) => *there = new,
        None => seen.push(new),
    }
}

fn seen_at(seen: &SeenWorld) -> DateTime<Local> {
    DateTime::from_timestamp(seen.at, 0).map_or_else(now, |at| at.with_timezone(&Local))
}

fn month_old(seen: &SeenWorld) -> bool {
    now().signed_duration_since(seen_at(seen)) > Duration::days(HELD_DAYS)
}

/// Where the backups from before `seen` begin in `items`, once it was compared.
fn before_seen(items: &[Item], seen: &SeenWorld) -> Option<usize> {
    let after = stamp_of(Path::new(&seen.after))?;
    items.iter().position(|item| item.at <= after)
}

/// Whether a world of `size` is too small to be the one that was `was` big.
fn is_loss(was: u64, size: u64) -> bool {
    was >= WORLD_FLOOR && size < was / 2
}

/// Whether one of `items` holds a world about as big as `was`. Compared by division, so no size overflows.
fn grown_back(items: &[Item], was: u64) -> bool {
    items.iter().any(|item| item.facts.world.is_some_and(|size| size >= was / 4 * 3))
}

/// The worlds of `known.seen` that are losses, each compared with the newest backup from before it. One there is no such
/// backup of stays as it was, not compared. Between two backups only the first counts, as the same ones are kept for both.
/// A backup of the very world the server started with, as one made ahead of an update, tells of the same loss.
fn losses(items: &[Item], known: Known) -> Vec<SeenWorld> {
    let mut lost: Vec<SeenWorld> = Vec::new();
    let answered = |seen: &&SeenWorld| known.mark.is_some_and(|mark| seen.at <= mark.at);
    for seen in known.seen.iter().filter(|seen| !answered(seen)) {
        let mut seen = seen.clone();
        if seen.was == 0 {
            let at = seen.at;
            let older = || items.iter().skip_while(move |item| item.at.timestamp() > at);
            let same = older()
                .take_while(|item| known.mark.is_none_or(|mark| item.at.timestamp() > mark.at))
                .take_while(|item| item.facts.world.is_none_or(|size| size == seen.size))
                .enumerate()
                .filter(|(_, item)| item.facts.world.is_some())
                .last();
            let older = || older().skip(same.map_or(0, |(index, _)| index + 1));
            if let Some((item, size)) = older().find_map(|item| Some((item, item.facts.world?))) {
                let chosen = known.mark.filter(|mark| item.at.timestamp() <= mark.at);
                let was = chosen.map_or(size, |mark| mark.size);
                if !is_loss(was, seen.size) {
                    continue;
                }
                let newest = older().next().and_then(|item| item.path.file_name());
                seen.after = newest.unwrap_or_default().to_string_lossy().into_owned();
                seen.was = was;
                seen.at = same.map_or(at, |(_, first)| first.at.timestamp());
            }
        }
        // Noted while the clock ran ahead.
        seen.at = seen.at.min(now().timestamp() + 60);
        match lost.iter_mut().find(|there| there.was > 0 && there.after == seen.after) {
            // Clearing the wild dinos explains the first, but not one found a day later.
            Some(there) if there.dinos && !seen.dinos => *there = seen,
            Some(_) => {}
            None => lost.push(seen),
        }
    }
    // After a month a world that grew back needs nothing from before it.
    lost.retain(|seen| {
        let over = || before_seen(items, seen).is_none_or(|from| grown_back(&items[..from], seen.was));
        !(seen.was > 0 && month_old(seen) && over())
    });
    lost
}

/// The last automatic backup of a world of about `was` in `items`. The one right before a loss may be incomplete, or of a
/// small world the lost one was restored over.
fn last_of(items: &[Item], was: u64) -> Option<PathBuf> {
    let before = || items.iter().filter(|item| !item.manual);
    before()
        .find(|item| item.whole && item.facts.world.is_some_and(|size| size >= was / 2))
        .or_else(|| before().find(|item| item.whole))
        .or_else(|| before().next())
        .map(|item| item.path.clone())
}

/// A world under half the size of the one before it may be a loss nobody has seen yet, so that first small backup and all
/// before it stay until the owner says it is meant to be so (`mark`). Once the world is back at three quarters, or a month
/// has passed, only that first one and the last from before it do. A new world can grow as big as the one that was lost, so
/// its size alone never lets go of the last copy within the month.
///
/// One seen as the server started is known to be another world whatever its size since, so only the owner or the month
/// ends that. Where this app had just cleared the wild dinos it goes as for one seen in a backup.
// shortcut: a loss seen only while the PC's clock ran ahead, and more than half grown back before the first backup after
// the clock was put right, isn't noticed until its date comes. Record the order backups were made in if that ever matters.
fn apart(items: &[Item], known: Known) -> Apart {
    let mark = known.mark;
    let mut apart = Apart::default();
    let mut builds = HashSet::new();
    for item in items.iter().filter(|item| item.whole && !item.manual) {
        // Of one build only the newest: an update that keeps failing mustn't push out the backups of earlier ones.
        if let Some(build) = &item.facts.before_update {
            if apart.before_update.len() < BEFORE_UPDATE_KEPT && (build.is_empty() || builds.insert(build)) {
                apart.before_update.insert(item.path.clone());
            }
        }
    }
    let worlds: Vec<(usize, u64)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| Some((index, item.facts.world?)))
        .collect();
    let settled = |item: &Item| mark.filter(|mark| item.at.timestamp() <= mark.at);
    let mut newest = usize::MAX;
    for (n, (index, world)) in worlds.iter().copied().enumerate() {
        let first = &items[index];
        if settled(first).is_some() {
            break;
        }
        let was = match worlds.get(n + 1) {
            Some((older, size)) => settled(&items[*older]).map_or(*size, |mark| mark.size),
            None => mark.map_or(0, |mark| mark.size),
        };
        let back = grown_back(&items[..index], was);
        let trimmed = now().signed_duration_since(first.at) > Duration::days(HELD_DAYS);
        if !is_loss(was, world) || (back && trimmed) {
            continue;
        }
        apart.small.insert(first.path.clone());
        if trimmed || back {
            apart.held.insert(first.path.clone());
            apart.held.extend(last_of(&items[index + 1..], was));
            if !trimmed {
                apart.held.extend(worlds.get(n + 1).map(|(older, _)| items[*older].path.clone()));
            }
        } else {
            apart
                .held
                .extend(items[index..].iter().filter(|item| !item.manual).map(|item| item.path.clone()));
        }
        // The newest one speaks for the rest.
        if apart.shrank.is_none() && !back {
            newest = index;
            apart.shrank = Some(Shrank {
                was,
                now: world,
                since: first.at,
                kept: 0,
                trimmed,
                at_start: false,
                dinos: false,
            });
        }
    }
    for seen in losses(items, known).iter().filter(|seen| seen.was > 0) {
        let Some(from) = before_seen(items, seen) else { continue };
        let trimmed = month_old(seen);
        let explained = seen.dinos && grown_back(&items[..from], seen.was);
        if trimmed || explained {
            apart.held.extend(last_of(&items[from..], seen.was));
        } else {
            let older = items[from..].iter().filter(|item| !item.manual);
            apart.held.extend(older.map(|item| item.path.clone()));
        }
        // The first small backup after it tells of the same loss, but not of the size the world was found with.
        if !explained && (newest == usize::MAX || from <= newest + 1) {
            newest = from;
            apart.shrank = Some(Shrank::seen(seen, trimmed));
        }
    }
    if let Some(shrank) = &mut apart.shrank {
        let held = items.iter().filter(|item| !item.manual && apart.held.contains(&item.path));
        shrank.kept = held.map(|item| item.size).sum();
    }
    apart
}

/// What the limits count, and what they leave alone.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Counts {
    /// Whole automatic backups the limits count.
    pub counted: usize,
    /// Automatic ones never deleted, as nothing shows that this server made them of this map, or they are damaged or
    /// dated in the future.
    pub unmanaged: usize,
    /// Those kept from before game updates, and their size.
    pub before_update: (usize, u64),
    pub shrank: Option<Shrank>,
    /// Every backup the limits leave alone.
    pub apart: HashSet<PathBuf>,
    /// Those of them kept because a world may have been lost.
    pub held: HashSet<PathBuf>,
    /// The first backup made after each loss, which holds the small world.
    pub small: HashSet<PathBuf>,
}

/// Why the limits leave a backup alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptFor {
    BeforeLoss,
    AfterLoss,
    BeforeUpdate,
}

impl Counts {
    /// Why the limits leave the backup at `path` alone, if they do. A loss matters more than an update.
    pub fn kept_for(&self, path: &Path) -> Option<KeptFor> {
        match (self.apart.contains(path), self.held.contains(path)) {
            (false, _) => None,
            (_, true) if self.small.contains(path) => Some(KeptFor::AfterLoss),
            (_, true) => Some(KeptFor::BeforeLoss),
            (_, false) => Some(KeptFor::BeforeUpdate),
        }
    }
}

pub fn counts<'a>(dir: &Path, map: &str, owner: &str, known: impl Into<Known<'a>>) -> Counts {
    let items = survey(dir, map, Some(owner), None);
    let apart = apart(&items, known.into());
    let all = list(dir).iter().filter(|(path, _)| !is_manual(path)).count();
    let before = items.iter().filter(|item| apart.before_update.contains(&item.path));
    Counts {
        counted: limited(&items, &apart, false).len(),
        unmanaged: all.saturating_sub(items.iter().filter(|item| !item.manual).count()),
        before_update: before.fold((0, 0), |(count, size), item| (count + 1, size + item.size)),
        shrank: apart.shrank,
        apart: apart.before_update.union(&apart.held).cloned().collect(),
        held: apart.held,
        small: apart.small,
    }
}

/// Whether the world shrank, going by the backups with `made` as the newest.
#[cfg(test)]
pub fn shrank<'a>(dir: &Path, map: &str, owner: &str, made: &Path, known: impl Into<Known<'a>>) -> Option<Shrank> {
    apart(&survey(dir, map, Some(owner), Some(made)), known.into()).shrank
}

/// What the backups say of the world, and what is left of the sizes seen as the server started.
#[derive(Debug, Default)]
pub struct Look {
    pub shrank: Option<Shrank>,
    pub seen: Vec<SeenWorld>,
}

/// Compares the world with the backups in `dir`, with `made` as the newest or else whichever is. None when the folder,
/// below `base`, can't be read, which says nothing either way.
pub fn look(dir: &Path, base: &Path, map: &str, owner: &str, made: Option<&Path>, known: Known) -> Option<Look> {
    let mut readable = true;
    let found = list_sized_reporting(dir, base, |_| readable = false);
    if !readable {
        return None;
    }
    let last = newest_whole(dir, map);
    // Of the same listing: one that fails a moment later would look like a folder without older backups.
    let items = survey_of(found.clone(), dir, map, Some(owner), made.or(last.as_deref()));
    let mut seen = losses(&items, known);
    // Without a backup from before it there was nothing to lose, unless there is one that can't be opened just now.
    let part = incomplete_of(map);
    let unread = |seen: &SeenWorld| {
        found.iter().any(|(path, at, _)| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            at.timestamp() <= seen.at && [map, &part].iter().any(|map| own_file(&name, map).is_some()) && facts(path).is_err()
        })
    };
    seen.retain(|seen| seen.was > 0 || (made.is_none() && unread(seen)));
    Some(Look {
        shrank: apart(&items, known).shrank,
        seen,
    })
}

/// As `shrank`, for the newest there is: as when the app is opened, or the first small backup was made by hand.
#[cfg(test)]
pub fn shrank_last(dir: &Path, map: &str, owner: &str, mark: Option<WorldMark>) -> Option<Shrank> {
    look(dir, dir, map, owner, None, mark.into())?.shrank
}

fn newest_whole(dir: &Path, map: &str) -> Option<PathBuf> {
    let latest = now() + Duration::minutes(1);
    let whole = |path: &Path| {
        path.file_name()?
            .to_str()
            .and_then(|name| own_file(name, map))
            .filter(|(_, zip)| *zip)
    };
    let mut found = list(dir).into_iter();
    found
        .find(|(path, at)| *at <= latest && whole(path).is_some())
        .map(|(path, _)| path)
}

/// When the last backup before the world shrank was made, if that was by hand of the world at its old size, as a wipe does.
pub fn by_hand_before(dir: &Path, map: &str, owner: &str, shrank: &Shrank) -> Option<DateTime<Local>> {
    let mine = |path: &Path| {
        let whole = own_file(path.file_name()?.to_str()?, map).is_some_and(|(_, zip)| zip);
        let facts = whole.then(|| facts(path).ok()).flatten()?;
        (facts.owner.as_deref() == Some(owner)).then_some(facts.world?)
    };
    let found = list(dir);
    let before = found.iter().filter(|(_, at)| *at < shrank.since);
    let (path, at, world) = before.filter_map(|(path, at)| Some((path, *at, mine(path)?))).next()?;
    (is_manual(path) && world >= shrank.was / 4 * 3).then_some(at)
}

/// The whole automatic backups of `map` that `owner` made, newest first, and all that the limits leave alone. Both come from
/// one look at the folder, below `base`, so one that couldn't be read just then is never taken for one that may go.
pub(crate) fn prunable(dir: &Path, base: &Path, map: &str, owner: &str, known: Known) -> io::Result<(Vec<Listed>, HashSet<PathBuf>)> {
    let items = survey_all(dir, base, map, Some(owner), None)?;
    let Apart { before_update, held, .. } = apart(&items, known);
    let whole = items.into_iter().filter(|item| item.whole && !item.manual);
    let whole = whole.map(|item| (item.path, item.at, item.size)).collect();
    Ok((whole, before_update.into_iter().chain(held).collect()))
}

/// How many of its automatic backups a server keeps: a number, or by age, with the minutes between them.
pub enum Limit {
    Newest(usize),
    Tiers(Retention, u32),
}

/// Deletes the whole automatic backups of `map` that `limit` has no place for. `made`, the backup just made, always stays
/// and counts, and so does the newest one even with a hand-edited limit of 0. The most recent copy of an optional
/// component that vanished stays too, even with a keep-one policy. Once it returns the normal limits apply again.
pub(crate) fn prune_complete<'a>(
    dir: &Path,
    map: &str,
    limit: &Limit,
    made: &Path,
    owner: Option<&str>,
    known: impl Into<Known<'a>>,
    mut warn: impl FnMut(String),
) -> io::Result<usize> {
    crate::paths::host::within_backup_root(dir, false, || {
        let items = survey_all(dir, dir, map, owner, Some(made))?;
        let apart = apart(&items, known.into());
        let all = limited(&items, &apart, false);
        let mut delete = match limit {
            Limit::Newest(max) => {
                let others = (*max).max(1) - usize::from(!is_manual(made) && !apart.has(made));
                all.iter()
                    .map(|(p, _)| p)
                    .filter(|p| *p != made)
                    .skip(others)
                    .cloned()
                    .collect::<HashSet<_>>()
            }
            Limit::Tiers(policy, period) => delete_set(&all, now(), policy, *period),
        };
        delete.remove(made);
        if !delete.is_empty() && owner.is_some() {
            let mut covered = facts(made)?.parts.clone();
            for item in items.iter().filter(|item| item.whole && !item.manual && item.path != made) {
                let missing = item.facts.parts.difference(&covered).copied().collect::<Vec<_>>();
                if !missing.is_empty() && delete.remove(&item.path) {
                    warn(format!(
                        "Kept {} beyond the backup limit because the new backup has no {}.",
                        item.path.display(),
                        missing.join(", ")
                    ));
                }
                covered.extend(&item.facts.parts);
            }
        }
        remove_all(all.into_iter().map(|(path, _)| path).filter(|path| delete.contains(path)), owner)
    })
}

/// What the limits count of `items`, newest first by name, with incomplete ones or without.
fn limited(items: &[Item], apart: &Apart, incomplete: bool) -> Vec<(PathBuf, DateTime<Local>)> {
    let mut all: Vec<_> = items
        .iter()
        .filter(|item| !item.manual && (item.whole || incomplete) && !apart.has(&item.path))
        .map(|item| (item.path.clone(), item.at))
        .collect();
    all.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    all
}

/// Deletes what it can. An archive that won't go doesn't keep the others; the error names the first. Each is opened once
/// more, as another file may have been put in its place since it was read.
fn remove_all(paths: impl Iterator<Item = PathBuf>, owner: Option<&str>) -> io::Result<usize> {
    let (mut removed, mut first) = (0, None);
    for path in paths {
        if !inspect_owner(&path, |_| Ok(())).is_ok_and(|by| owner.is_none_or(|owner| by.as_deref() == Some(owner))) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) => first = first.or(Some(io::Error::new(error.kind(), format!("{}: {error}", path.display())))),
        }
    }
    first.map_or(Ok(removed), Err)
}

/// Deletes `owner`'s automatic incomplete backups of `map` that `limit` has no place for among all its
/// automatic ones, but only those older than `made`, a whole backup just made: until then each may hold
/// the only copy of the world as it was. Whole ones are counted, never touched.
pub fn prune_incomplete<'a>(
    dir: &Path,
    map: &str,
    limit: &Limit,
    made: &Path,
    owner: &str,
    known: impl Into<Known<'a>>,
) -> io::Result<usize> {
    crate::paths::host::within_backup_root(dir, false, || {
        let whole = made
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| own_file(n, map))
            .filter(|(_, zip)| *zip);
        let Some((protected, _)) = whole else { return Ok(0) };
        let items = survey_all(dir, dir, map, Some(owner), Some(made))?;
        let all = limited(&items, &apart(&items, known.into()), true);
        let over: HashSet<PathBuf> = match limit {
            Limit::Newest(most) => all.into_iter().skip((*most).max(1)).map(|(path, _)| path).collect(),
            Limit::Tiers(policy, period) => delete_set(&all, now(), policy, *period),
        };
        let gone = items
            .into_iter()
            .filter(|item| !item.whole && item.at < protected && over.contains(&item.path));
        remove_all(gone.map(|item| item.path), Some(owner))
    })
}

/// The fewest incomplete backups a server keeps while nothing whole is newer.
const INCOMPLETE_FEWEST: usize = 10;

/// After an automatic incomplete backup, `made`: keeps the newest `most` of `owner`'s of `map`, and never fewer than
/// INCOMPLETE_FEWEST, or all of them without one. Nothing whole may be newer, but one file that can never be read
/// mustn't fill the drive. Gives how many were deleted, and how many are left and their size.
pub fn limit_incomplete<'a>(
    dir: &Path,
    map: &str,
    most: Option<usize>,
    made: &Path,
    owner: &str,
    known: impl Into<Known<'a>>,
) -> io::Result<(usize, usize, u64)> {
    crate::paths::host::within_backup_root(dir, false, || {
        let mut items = survey_all(dir, dir, map, Some(owner), Some(made))?;
        let apart = apart(&items, known.into());
        items.retain(|item| !item.whole && !item.manual);
        let most = most.map_or(usize::MAX, |most| most.max(INCOMPLETE_FEWEST));
        let over: Vec<PathBuf> = items
            .iter()
            .filter(|item| item.path != made && !apart.has(&item.path))
            .skip(most - 1)
            .map(|item| item.path.clone())
            .collect();
        // Oldest first.
        let gone = remove_all(over.iter().rev().cloned(), Some(owner))?;
        let left: Vec<&Item> = items.iter().filter(|item| !over.contains(&item.path)).collect();
        Ok((gone, left.len(), left.iter().map(|item| item.size).sum()))
    })
}

/// Too little space for a backup, by an estimate made before anything is written.
#[derive(Debug, Clone, PartialEq)]
pub struct NoRoom {
    pub drive: String,
    pub free: u64,
    pub need: u64,
}

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size = crate::process::format_bytes;
        write!(
            f,
            "{} has {} free and it needs about {}",
            self.drive,
            size(self.free),
            size(self.need)
        )
    }
}

impl std::error::Error for NoRoom {}

/// Left free on the drive, so a game sharing it can still save.
const ROOM_LEFT: u64 = 256 << 20;
/// Whole automatic backups that are never deleted to make room.
const ROOM_KEEPS: usize = 3;

/// Folders where deleting backups gave no space back, as on a network drive with a recycle bin, and when that was seen.
static NO_GAIN: LazyLock<Mutex<HashMap<PathBuf, std::time::Instant>>> = LazyLock::new(Default::default);
const NO_GAIN_FOR: StdDuration = StdDuration::from_secs(24 * 60 * 60);

/// What a backup is about to be made of, and whose it is.
pub struct Plan<'a> {
    pub saves: &'a Path,
    pub folder: &'a Path,
    pub what: &'a Contents,
    pub everything: bool,
    pub owner: &'a str,
    pub mark: Option<WorldMark>,
    pub seen: &'a [SeenWorld],
}

/// Checks that the drive has room for the backup, and deletes the oldest automatic ones when that is enough to make it.
/// The copy taken of each file lies beside the archive, so there is one drive to ask. An unknown amount of free space,
/// which some network drives report as none, never stops a backup. With `may_delete` false, as in a folder several
/// servers share, nothing is deleted.
// shortcut: backups running side by side don't add up what they need, and one that then fills the drive fails and cleans
// up as before. Reserve space across them if two at once often run a drive short.
pub fn make_room(plan: &Plan, may_delete: bool, free: impl Fn() -> Option<u64>) -> io::Result<usize> {
    let free = || free().filter(|free| *free > 0);
    let Some(now) = free() else { return Ok(0) };
    let listed = survey_all(plan.folder, plan.folder, &plan.what.map, Some(plan.owner), None);
    // Part of a listing still tells about how much is needed, but not what may go.
    let may_delete = may_delete && listed.is_ok();
    let items = listed.unwrap_or_else(|_| survey(plan.folder, &plan.what.map, Some(plan.owner), None));
    let need = room_needed(plan, &items);
    if now >= need {
        return Ok(0);
    }
    let gone = if may_delete {
        crate::paths::host::within_backup_root(plan.folder, false, || Ok(free_up(plan, &items, need, now, &free)))?
    } else {
        0
    };
    match free() {
        Some(free) if free < need => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            NoRoom {
                drive: drive_of(plan.folder),
                free,
                need,
            },
        )),
        _ => Ok(gone),
    }
}

fn free_up(plan: &Plan, items: &[Item], need: u64, mut now: u64, free: &dyn Fn() -> Option<u64>) -> usize {
    let no_gain = || crate::engine::lock(&NO_GAIN);
    if no_gain().get(plan.folder).is_some_and(|at| at.elapsed() < NO_GAIN_FOR) {
        return 0;
    }
    let known = Known {
        mark: plan.mark,
        seen: plan.seen,
    };
    let apart = apart(items, known);
    let whole = || items.iter().filter(|item| item.whole && !item.manual);
    let newest = whole().next().map(|item| item.at);
    let mut kept: HashSet<&Path> = whole().take(ROOM_KEEPS).map(|item| item.path.as_path()).collect();
    // As with the limits, the most recent copy of mod saves, cluster data or a settings file stays.
    let mut covered = BTreeSet::new();
    for item in whole() {
        if !item.facts.parts.is_subset(&covered) {
            kept.insert(&item.path);
        }
        covered.extend(&item.facts.parts);
    }
    let spare: Vec<&Item> = items
        .iter()
        .rev()
        .filter(|item| !item.manual && !apart.has(&item.path) && !kept.contains(item.path.as_path()))
        // An incomplete one may hold the only copy of the world as it was until a whole one is newer.
        .filter(|item| item.whole || newest.is_some_and(|newest| item.at < newest))
        .collect();
    // Deleting some and still having no room would only lose them.
    if now.saturating_add(spare.iter().map(|item| item.size).sum()) < need {
        return 0;
    }
    let mut removed = 0;
    for item in spare {
        if !remove_all(std::iter::once(item.path.clone()), Some(plan.owner)).is_ok_and(|gone| gone > 0) {
            continue;
        }
        removed += 1;
        let Some(after) = free() else { break };
        if after >= need {
            break;
        }
        if after.saturating_sub(now) < item.size / 2 {
            no_gain().insert(plan.folder.to_path_buf(), std::time::Instant::now());
            break;
        }
        now = after;
    }
    removed
}

/// The largest file, copied beside the archive first, and an archive that packs as well as the last one did.
fn room_needed(plan: &Plan, items: &[Item]) -> u64 {
    let what = plan.what;
    let out = fs::canonicalize(plan.folder).ok();
    let mut links = Vec::new();
    // What can't be read here is reported by the backup itself.
    let mut files = pick_files(plan.saves, what, plan.everything, out.as_deref(), &mut links).unwrap_or_default();
    for folder in what.cluster.iter().map(|(_, folder)| folder).chain(&what.save_games) {
        let _ = walk(folder, out.as_deref(), &mut files, &mut links);
    }
    let sizes = files.iter().filter_map(|path| fs::metadata(path).ok()).map(|meta| meta.len());
    let (largest, total) = sizes.fold((0u64, 0u64), |(largest, total), size| {
        (largest.max(size), total.saturating_add(size))
    });
    let last = items.iter().find(|item| item.whole && item.facts.unpacked > 0);
    let packed = match last {
        Some(last) => total as f64 * (last.size as f64 / last.facts.unpacked as f64).min(1.0) * 1.1,
        None => total as f64 / 2.0,
    };
    largest.saturating_add(packed as u64).saturating_add(ROOM_LEFT)
}

fn drive_of(folder: &Path) -> String {
    // A share is named by its path, which isn't for others to read.
    match crate::checks::drive_name(folder).filter(|name| !name.starts_with('\\')) {
        Some(name) => format!("Drive {name}"),
        None => "The backup drive".into(),
    }
}
