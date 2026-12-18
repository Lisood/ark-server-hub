//! Storage and background jobs for imported creature and item lists.

use super::parse_list;
use crate::ini;

/// One creature or item from a list the user imported: what it is called and its class name.
#[derive(Clone, Debug, PartialEq)]
pub struct Named {
    pub name: String,
    pub class: String,
}

/// Which imported list: creatures for dino replacements, items for crafting costs and stack sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum ListKind {
    Creatures,
    Items,
}

impl ListKind {
    fn file(self) -> &'static str {
        match self {
            ListKind::Creatures => "creatures.tsv",
            ListKind::Items => "items.tsv",
        }
    }
}

type VersionedNameLists<T> = std::sync::Mutex<[Option<(u64, T)>; 2]>;

/// The lists as read from disk once, so the boxes don't touch the disk on every frame. Each comes with the number
/// of the change that made it, and only a newer change replaces it, whichever finishes first.
pub(super) static LISTS: VersionedNameLists<std::sync::Arc<Vec<Named>>> = std::sync::Mutex::new([None, None]);
/// Set while a list is being read for the first time.
static LOADING: [std::sync::atomic::AtomicBool; 2] = [std::sync::atomic::AtomicBool::new(false), std::sync::atomic::AtomicBool::new(false)];
/// When and why each list's file last couldn't be read.
static READ_FAILED: std::sync::Mutex<[Option<(std::time::Instant, String)>; 2]> = std::sync::Mutex::new([None, None]);
const READ_RETRY: std::time::Duration = std::time::Duration::from_secs(3);
/// Numbers the changes to the lists as they are made.
static CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The newest change each list's file has taken. Held while the file is written or deleted, so those go one at a
/// time, and one that is no longer the newest is left out instead of landing over a later one.
static ON_DISK: std::sync::Mutex<[u64; 2]> = std::sync::Mutex::new([0, 0]);
const LIST_LIMIT: u64 = 40 * 1024 * 1024;
fn list_file(kind: ListKind) -> std::path::PathBuf {
    crate::config::data_dir().join("Lists").join(kind.file())
}

pub(super) fn next_change() -> u64 {
    CHANGES.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1
}

/// Runs `change` on a list's file unless a newer change has already reached it. None when it was left out.
pub(super) fn commit_to<T>(
    on_disk: &std::sync::Mutex<[u64; 2]>,
    kind: ListKind,
    number: u64,
    change: impl FnOnce() -> Result<T, String>,
) -> Option<Result<T, String>> {
    let mut done = crate::engine::lock(on_disk);
    if done[kind as usize] > number {
        return None;
    }
    let result = change();
    if result.is_ok() {
        done[kind as usize] = number;
    }
    Some(result)
}

fn commit<T>(kind: ListKind, number: u64, change: impl FnOnce() -> Result<T, String>) -> Option<Result<T, String>> {
    commit_to(&ON_DISK, kind, number, change)
}

/// The imported list, empty when there is none. The first call reads it on another thread, and until that is
/// done it shows as empty, so a box never waits on the drive.
pub(in crate::ui) fn list(kind: ListKind) -> std::sync::Arc<Vec<Named>> {
    use std::sync::atomic::Ordering;
    if let Some((_, found)) = &crate::engine::lock(&LISTS)[kind as usize] {
        return found.clone();
    }
    // After a failed read, the next try waits a moment rather than running on every frame.
    let waiting = crate::engine::lock(&READ_FAILED)[kind as usize]
        .as_ref()
        .is_some_and(|(at, _)| at.elapsed() < READ_RETRY);
    if !waiting && !LOADING[kind as usize].swap(true, Ordering::AcqRel) {
        std::thread::spawn(move || {
            match read_list(&list_file(kind)) {
                Ok(items) => {
                    // A list set meanwhile, by an import or an edit, is newer than the file just read.
                    crate::engine::lock(&LISTS)[kind as usize].get_or_insert((0, std::sync::Arc::new(items)));
                    crate::engine::lock(&READ_FAILED)[kind as usize] = None;
                }
                // Not turned into an empty list: the editors would then save one added row over the real file.
                Err(why) => crate::engine::lock(&READ_FAILED)[kind as usize] = Some((std::time::Instant::now(), why.to_string())),
            }
            LOADING[kind as usize].store(false, Ordering::Release);
            crate::ui::redraw::wake();
        });
    }
    std::sync::Arc::default()
}

/// Why the list's file couldn't be read, while it hasn't been. The list isn't loaded then, so it can't be edited.
pub(in crate::ui) fn read_problem(kind: ListKind) -> Option<String> {
    crate::engine::lock(&READ_FAILED)[kind as usize]
        .as_ref()
        .filter(|_| !loaded(kind))
        .map(|(_, why)| why.clone())
}

/// A list's rows from its file. A list never imported has no file and is empty, but a file that can't be read is
/// an error, as it could be a real list the drive will give back.
pub(super) fn read_list(path: &std::path::Path) -> std::io::Result<Vec<Named>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let rows = text.lines().filter_map(|line| line.split_once('\t')).map(|(name, class)| Named {
        name: name.to_string(),
        class: class.to_string(),
    });
    Ok(rows.filter(|n| !n.class.is_empty()).collect())
}

/// True once the list has been read, so an editor opened on it starts from the real names.
pub(in crate::ui) fn loaded(kind: ListKind) -> bool {
    crate::engine::lock(&LISTS)[kind as usize].is_some()
}

pub(super) fn set_list(kind: ListKind, number: u64, items: Vec<Named>) {
    let mut lists = crate::engine::lock(&LISTS);
    let slot = &mut lists[kind as usize];
    if slot.as_ref().is_none_or(|(known, _)| *known <= number) {
        *slot = Some((number, std::sync::Arc::new(items)));
    }
}

/// Reads and checks a CSV the user chose.
fn read_import(path: &std::path::Path) -> Result<Vec<Named>, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("That file couldn't be opened: {e}"))?
        .len();
    if size > LIST_LIMIT {
        return Err("That file is too big to be a list of names.".into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("That file couldn't be read: {e}"))?;
    parse_list(&ini::decode(&bytes))
}

/// Reads a CSV the user chose and keeps its names and class names in the app folder, all on another thread, as
/// the file can be big and the drive slow. The result is reported as a toast.
pub(in crate::ui) fn import_list(
    engine: &std::sync::Arc<crate::engine::Engine>,
    kind: ListKind,
    title: &'static str,
    path: std::path::PathBuf,
) {
    let (engine, number) = (engine.clone(), next_change());
    std::thread::spawn(move || {
        let imported = read_import(&path).and_then(|items| {
            let count = items.len();
            match commit(kind, number, || write_list(kind, &items)) {
                Some(written) => written.map(|()| {
                    set_list(kind, number, items);
                    count
                }),
                None => Err("The list was changed again before the import finished, so it was left out.".into()),
            }
        });
        match imported {
            Ok(count) => engine.toast_only_with(crate::notices::Tone::Good, format!("{title} list imported: {count} names")),
            Err(why) => engine.toast_error(why),
        }
        crate::ui::redraw::wake();
    });
}

fn write_list(kind: ListKind, items: &[Named]) -> Result<(), String> {
    let text: String = items
        .iter()
        .map(|n| {
            format!(
                "{}\t{}\n",
                n.name.replace(['\t', '\r', '\n'], " "),
                n.class.replace(['\t', '\r', '\n'], "")
            )
        })
        .collect();
    let file = list_file(kind);
    std::fs::create_dir_all(file.parent().unwrap_or(std::path::Path::new(".")))
        .and_then(|()| crate::config::atomic_write(&file, text.as_bytes()))
        .map_err(|e| format!("The list couldn't be saved: {e}"))
}

/// The newest list of each kind waiting to be written, with its change number, so quick changes in a row cost one write.
static WAITING: VersionedNameLists<Vec<Named>> = std::sync::Mutex::new([None, None]);
static WRITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Why each list's last background write failed, shown by its manager.
pub(super) static SAVE_PROBLEM: std::sync::Mutex<[Option<String>; 2]> = std::sync::Mutex::new([None, None]);

/// Changes what the boxes suggest now, and writes the file after, off this thread so a change in the manager never
/// waits on the drive.
pub(super) fn save_later(engine: &std::sync::Arc<crate::engine::Engine>, kind: ListKind, items: Vec<Named>) {
    use std::sync::atomic::Ordering;
    let engine = engine.clone();
    let number = next_change();
    set_list(kind, number, items.clone());
    let mut waiting = crate::engine::lock(&WAITING);
    waiting[kind as usize] = Some((number, items));
    if WRITING.swap(true, Ordering::AcqRel) {
        return;
    }
    drop(waiting);
    std::thread::spawn(move || loop {
        let job = {
            let mut waiting = crate::engine::lock(&WAITING);
            let job = waiting
                .iter_mut()
                .enumerate()
                .find_map(|(at, slot)| slot.take().map(|(number, items)| (at, number, items)));
            // Said under the same lock a new job is added with, so none can be left unwritten.
            if job.is_none() {
                WRITING.store(false, Ordering::Release);
            }
            job
        };
        let Some((at, number, items)) = job else { return };
        let kind = if at == ListKind::Creatures as usize {
            ListKind::Creatures
        } else {
            ListKind::Items
        };
        match commit(kind, number, || write_list(kind, &items)) {
            Some(Ok(())) => {
                crate::engine::lock(&SAVE_PROBLEM)[kind as usize] = None;
            }
            Some(Err(why)) => {
                // Told here too, as the manager may have been closed before the write ran.
                engine.toast_error(why.clone());
                crate::engine::lock(&SAVE_PROBLEM)[kind as usize] = Some(why);
                crate::ui::redraw::wake();
            }
            None => {}
        }
    });
}

pub(super) fn remove_list_at(path: &std::path::Path, publish: impl FnOnce()) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("The list couldn't be removed: {error}")),
    }
    publish();
    Ok(())
}

/// Publishes the empty list only after its file is gone. A failed deletion doesn't supersede a pending save.
pub(in crate::ui) fn remove_list(engine: &std::sync::Arc<crate::engine::Engine>, kind: ListKind, title: &'static str) {
    let engine = engine.clone();
    let number = next_change();
    std::thread::spawn(move || {
        match commit(kind, number, || {
            remove_list_at(&list_file(kind), || set_list(kind, number, Vec::new()))
        }) {
            Some(Ok(())) => engine.toast(format!("{title} list removed")),
            Some(Err(why)) => engine.toast_error(why),
            None => engine.toast_only_with(
                crate::notices::Tone::Info,
                format!("{title} list was changed again, so it wasn't removed"),
            ),
        }
        crate::ui::redraw::wake();
    });
}
