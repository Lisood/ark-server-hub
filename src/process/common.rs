//! Process helpers that are the same on every system: CPU choices, priority names and sizes.
use std::path::Path;

/// Show-window values for normal, minimised and hidden server windows.
pub const WINDOW_STATES: [(&str, u16); 3] = [("Normal", 1), ("Minimised", 7), ("Hidden", 0)];

/// The CPUs given to `--affinity`, in hex. None for nothing usable.
pub fn parse_affinity(text: &str) -> Option<usize> {
    usize::from_str_radix(text.trim(), 16).ok().filter(|mask| *mask != 0)
}

/// Saved settings hold these positions, so new levels go on the end.
pub const PRIORITY_NAMES: [&str; 6] = ["Normal", "Above normal", "High", "Realtime", "Below normal", "Low"];
/// The same levels from highest to lowest, for showing in a list.
pub const PRIORITY_ORDER: [u8; 6] = [3, 2, 1, 0, 4, 5];

/// One logical CPU, as Windows lists it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cpu {
    pub(super) id: u32,
    pub(super) group: u16,
    pub(super) number: u8,
}

impl Cpu {
    /// What saved settings call it: its place in a mask for the first group, and above 63 for the others.
    pub fn index(self) -> u32 {
        u32::from(self.group) * 64 + u32::from(self.number)
    }
}

/// Whether a CPU is chosen, given the mask for the first group and the list for the others.
pub(super) fn cpu_chosen(mask: u64, extra: &[u32], index: u32) -> bool {
    if index < 64 {
        mask & (1 << index) != 0
    } else {
        extra.contains(&index)
    }
}

/// What the core grid shows for each of this PC's CPUs, given by their `Cpu::index`. No CPU chosen
/// (or only ones this PC lacks) means every CPU may be used, so all of them show as ticked.
pub fn ticked_cpus(mask: u64, extra: &[u32], indexes: &[u32]) -> Vec<bool> {
    let ticks: Vec<bool> = indexes.iter().map(|index| cpu_chosen(mask, extra, *index)).collect();
    if ticks.contains(&true) {
        ticks
    } else {
        vec![true; indexes.len()]
    }
}

/// Turns the grid back into what is saved: the mask for the first group and the list for the rest.
/// Every CPU ticked is saved as no limit. Nothing ticked gives None, as at least one must stay ticked.
pub fn cpu_choice(indexes: &[u32], ticks: &[bool]) -> Option<(u64, Vec<u32>)> {
    let chosen: Vec<u32> = indexes.iter().zip(ticks).filter(|(_, on)| **on).map(|(index, _)| *index).collect();
    if chosen.is_empty() {
        return None;
    }
    if chosen.len() == indexes.len() {
        return Some((0, Vec::new()));
    }
    let mask = chosen
        .iter()
        .filter(|index| **index < 64)
        .fold(0u64, |mask, index| mask | 1 << index);
    Some((mask, chosen.into_iter().filter(|index| *index >= 64).collect()))
}

/// Chosen CPUs, by `Cpu::index`, that `have` lacks, as when settings were made on a bigger PC.
pub(super) fn missing_cpus(have: &[u32], mask: u64, extra: &[u32]) -> Vec<u32> {
    let mut missing: Vec<u32> = (0..64)
        .filter(|i| mask & (1 << i) != 0)
        .chain(extra.iter().copied().filter(|i| *i >= 64))
        .filter(|i| !have.contains(i))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    missing
}

/// A sorted list as ranges: `0-3, 8`.
pub(super) fn ranges(list: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0;
    while start < list.len() {
        let mut end = start;
        while end + 1 < list.len() && list[end + 1] == list[end] + 1 {
            end += 1;
        }
        parts.push(if end == start {
            list[start].to_string()
        } else {
            format!("{}-{}", list[start], list[end])
        });
        start = end + 1;
    }
    parts.join(", ")
}

/// What to tell about chosen CPUs a PC with the CPUs `have` (`Cpu::index`, sorted) lacks, or None when
/// it has them all. Used for the log, with the server's name before it, and for the CPU grid.
pub fn missing_note(have: &[u32], mask: u64, extra: &[u32], running: bool) -> Option<String> {
    let missing = missing_cpus(have, mask, extra);
    if missing.is_empty() {
        return None;
    }
    let kept: Vec<u32> = have.iter().copied().filter(|index| cpu_chosen(mask, extra, *index)).collect();
    let (noun, verb) = if missing.len() == 1 { ("CPU", "isn't") } else { ("CPUs", "aren't") };
    // `set_cpus` changes nothing when none remain, so a running server keeps the limit it has.
    let then = match (kept.is_empty(), running) {
        (false, _) => format!("using {}", ranges(&kept)),
        (true, true) => "the current CPU limit was left unchanged".to_string(),
        (true, false) => "no CPU limit set".to_string(),
    };
    Some(format!(
        "{noun} {} {verb} on this PC (it has {}); {then}",
        ranges(&missing),
        ranges(have)
    ))
}

/// Logs the missing CPUs of a server's choice under its name, once per change of what is said, so
/// a watch that applies the same limit again and again doesn't repeat it.
pub fn warn_missing_cpus(server: &str, mask: u64, extra: &[u32], running: bool) {
    static SAID: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> = std::sync::Mutex::new(None);
    let have: Vec<u32> = super::cpus().iter().map(|cpu| cpu.index()).collect();
    let note = missing_note(&have, mask, extra, running);
    let mut said = crate::engine::lock(&SAID);
    let said = said.get_or_insert_with(Default::default);
    match note {
        Some(note) if said.get(server) != Some(&note) => {
            crate::engine::write_app_log(server, &note);
            said.insert(server.to_string(), note);
        }
        Some(_) => {}
        None => {
            said.remove(server);
        }
    }
}

/// Bytes used by everything under `path`. Links and junctions are skipped, as one pointing back up
/// the tree would never end.
pub fn folder_size(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.file_type() {
            Ok(kind) if kind.is_symlink() => 0,
            Ok(kind) if kind.is_dir() => folder_size(&e.path()),
            _ => e.metadata().map_or(0, |m| m.len()),
        })
        .sum()
}

/// `1536000` -> `1.5 MB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Opens this app again once this copy has closed, as only one can run at a time.
pub fn reopen() -> bool {
    reopen_with(std::iter::empty::<&str>(), &[])
}

/// As `reopen`, after the window broke, which the new copy says. `hidden` keeps a window hidden on purpose so.
pub fn reopen_after_crash(hidden: bool) -> bool {
    reopen_with(
        std::iter::empty::<&str>(),
        if hidden { &["--crashed", "--background"] } else { &["--crashed"] },
    )
}

pub(crate) fn reopen_with(first: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>, more: &[&str]) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new(exe)
        .args(first)
        .args(["--after", &std::process::id().to_string()])
        .args(super::affinity_args())
        .args(more)
        .spawn()
        .is_ok()
}

/// The one `loader` started, so servers sharing a folder never pick up each other's game. Its own
/// child is no longer free once another server follows it. Failing a child, a copy no server
/// watches, that nothing watched started, and that `ours` says is this launch is taken, but only
/// when it is the only such copy: two that could be it are both left for their own servers.
pub(super) fn pick_started(running: &[(u32, u32)], loader: u32, taken: &[u32], ours: impl Fn(u32) -> bool) -> Option<u32> {
    if let Some((pid, _)) = running.iter().find(|(_, parent)| *parent == loader) {
        return (!taken.contains(pid)).then_some(*pid);
    }
    let mut strays = running
        .iter()
        .filter(|(pid, parent)| !taken.contains(pid) && !taken.contains(parent) && ours(*pid));
    match (strays.next(), strays.next()) {
        (Some((pid, _)), None) => Some(*pid),
        _ => None,
    }
}
