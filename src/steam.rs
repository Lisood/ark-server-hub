//! Installs and updates server files through SteamCMD.
use crate::conpty;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// SteamCMD can't share its folder. A job waits for a build check to end, and a check skips a job.
#[cfg(not(test))]
static STEAMCMD: std::sync::Mutex<()> = std::sync::Mutex::new(());
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
/// How long to wait for the rest of SteamCMD's output once it has exited.
#[cfg(not(target_os = "linux"))]
const BUILD_READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
const BUILD_CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
const APP_ID: u32 = 2_430_930;
const API_RELEASE_URL: &str = "https://api.github.com/repos/ArkServerApi/AsaApi/releases/latest";
/// Where the API's own releases are, so a link to anything else in the answer is never downloaded and run.
const API_DOWNLOADS: &str = "https://github.com/ArkServerApi/AsaApi/releases/download/";
/// How long GitHub's answer is used for, shared by every server as GitHub limits each PC.
const API_FRESH: Duration = Duration::from_secs(30 * 60);
/// The wait after a failure when GitHub doesn't name one.
const API_RETRY: Duration = Duration::from_secs(2 * 60);
/// Added to the time GitHub names, so the next try doesn't land just before it.
const API_MARGIN: i64 = 5;
/// Upper bound on how long a GitHub Retry-After / reset header can pause API checks.
const API_MAX_WAIT: Duration = Duration::from_secs(24 * 3600);
const API_LOW_LIMIT: u32 = 5;
/// Bound SteamCMD app-info output so a misbehaving process cannot exhaust memory.
const MAX_APP_INFO_BYTES: usize = 16 << 20;
#[cfg(not(target_os = "linux"))]
const STEAMCMD_ARCHIVE: &str = "steamcmd.zip";
#[cfg(target_os = "linux")]
const STEAMCMD_ARCHIVE: &str = "steamcmd_linux.tar.gz";

/// Downloads SteamCMD into `dir` and returns the path to its program.
pub fn download_steamcmd(dir: &Path) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    crate::paths::FileId::directory(dir).map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    let _lock = conpty::steamcmd_lock(dir).map_err(|e| e.to_string())?;
    let url = format!("https://steamcdn-a.akamaihd.net/client/installer/{STEAMCMD_ARCHIVE}");
    let mut response = crate::net::asset_get(
        &url,
        |host| {
            matches!(
                host,
                "steamcdn-a.akamaihd.net" | "cdn.cloudflare.steamstatic.com" | "cdn.akamai.steamstatic.com"
            )
        },
        Duration::from_secs(30 * 60),
    )?;
    install_steamcmd(response.body_mut().with_config().limit(MAX_DOWNLOAD).reader(), dir).map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
fn install_steamcmd(download: impl io::Read, dir: &Path) -> io::Result<PathBuf> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let root = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    let name = format!(".steamcmd-{}", crate::config::new_id());
    let stage = PathBuf::from(format!("/proc/self/fd/{}", root.as_raw_fd())).join(&name);
    std::fs::DirBuilder::new().mode(0o700).create(&stage)?;
    let held = crate::linux::fs::child_dir(root.as_fd(), name.as_ref(), false).inspect_err(|_| {
        let _ = std::fs::remove_dir(&stage);
    })?;
    let private = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
    let result = (|| {
        let mut archive = std::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(private.join(STEAMCMD_ARCHIVE))?;
        if io::copy(&mut download.take(MAX_DOWNLOAD + 1), &mut archive)? > MAX_DOWNLOAD {
            return Err(io::Error::other("SteamCMD download is too large"));
        }
        unpack_steamcmd(&mut archive, &private, held.as_fd(), root.as_fd())?;
        Ok(dir.join("steamcmd.sh"))
    })();
    // Only clean up our own fixed names through the held descriptor. Never
    // recursively delete whatever might be at the stage's original path.
    for member in STEAMCMD_MEMBERS.into_iter().chain([STEAMCMD_ARCHIVE]) {
        let leaf = member.strip_prefix("linux32/").unwrap_or(member);
        let _ = std::fs::remove_file(private.join(leaf));
    }
    if let Err(error) = std::fs::remove_dir(&stage) {
        crate::engine::write_app_log("app", &format!("SteamCMD staging folder cleanup failed: {error}"));
    }
    result
}

/// Valve ships a small Windows bootstrap program. Never extract arbitrary ZIP paths
/// into a working installation or mistake an old steamcmd.exe for the new one.
#[cfg(not(target_os = "linux"))]
fn install_steamcmd(download: impl io::Read, dir: &Path) -> io::Result<PathBuf> {
    install_checked_steamcmd(download, dir, verify_valve)
}

#[cfg(not(target_os = "linux"))]
fn install_checked_steamcmd(
    download: impl io::Read,
    dir: &Path,
    verify: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
) -> io::Result<PathBuf> {
    use io::Read;
    const MAX_ZIP: u64 = 16 * 1024 * 1024;
    const MAX_PROGRAM: u64 = 64 * 1024 * 1024;
    const NAME: &str = "steamcmd.exe";
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut bytes = Vec::new();
    download.take(MAX_ZIP + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ZIP {
        return Err(invalid("SteamCMD download is too large"));
    }
    let mut zip = zip::ZipArchive::new(io::Cursor::new(bytes))
        .map_err(|_| invalid("SteamCMD download is incomplete or isn't a ZIP file. Try again"))?;
    let name = {
        if zip.has_duplicate_names() {
            return Err(invalid("The SteamCMD download contains duplicate file names"));
        }
        let mut found = None;
        for name in zip.file_names() {
            let name = name?;
            if name.eq_ignore_ascii_case(NAME) && found.replace(name.into_owned()).is_some() {
                return Err(invalid("The download contains more than one steamcmd.exe"));
            }
        }
        found.ok_or_else(|| invalid("The download does not contain steamcmd.exe"))?
    };
    let entry = zip.by_name(&name)?;
    let size = entry.size();
    if !entry.is_file()
        || entry.unix_mode().is_some_and(|mode| !matches!(mode & 0o170_000, 0 | 0o100_000))
        || !(1..=MAX_PROGRAM).contains(&size)
    {
        return Err(invalid("The download does not contain a usable steamcmd.exe"));
    }
    // Read through EOF for the ZIP's checksum, with a second bound on the actual output.
    let mut program = Vec::new();
    entry.take(size + 1).read_to_end(&mut program)?;
    if program.len() as u64 != size || !windows_bootstrap(&program) {
        return Err(invalid(
            "The downloaded steamcmd.exe is damaged or isn't a Windows program. Try again",
        ));
    }
    let path = dir.join(NAME);
    let _turn = match turn_of(&path).try_lock() {
        Ok(turn) => turn,
        Err(std::sync::TryLockError::Poisoned(turn)) => turn.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err(io::Error::other("SteamCMD is busy. Try again after the current job finishes"))
        }
    };
    // Prevent the installation directory from being moved while PowerShell
    // opens the verification copy by name and we publish the checked bytes.
    #[cfg(windows)]
    let _directory = {
        use std::os::windows::fs::OpenOptionsExt;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const READ_ATTRIBUTES: u32 = 0x80;
        let directory = std::fs::File::options()
            .access_mode(READ_ATTRIBUTES)
            .share_mode(3)
            .custom_flags(BACKUP_SEMANTICS | crate::paths::OPEN_REPARSE_POINT)
            .open(dir)?;
        let meta = directory.metadata()?;
        if !meta.is_dir() || crate::paths::is_reparse(&meta) {
            return Err(io::Error::other("Choose an ordinary SteamCMD installation directory"));
        }
        directory
    };
    verify(dir, &program)?;
    crate::config::atomic_write(&path, &program)?;
    Ok(path)
}

/// Check the publisher before publishing the in-memory ZIP bytes. Keep the
/// verification copy read-only and pinned, and reject a swap before the pin.
#[cfg(windows)]
fn verify_valve(dir: &Path, program: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Stdio;
    const VERIFY: &str = r"
$ErrorActionPreference = 'Stop'
$signature = Get-AuthenticodeSignature -LiteralPath $env:ARK_HUB_STEAM_CHECK
if ($signature.Status -ne 'Valid') { exit 1 }
$publisher = $signature.SignerCertificate.GetNameInfo('SimpleName', $false)
if ($publisher -notin 'Valve', 'Valve Corp', 'Valve Corp.', 'Valve Corporation') { exit 1 }
[Console]::Write('verified')
";
    sweep_stale_steamcmd_checks(dir);
    let path = std::path::absolute(dir)?.join(format!(".steamcmd-{}.exe", crate::config::new_id()));
    let mut file = std::fs::File::options().write(true).create_new(true).share_mode(0).open(&path)?;
    let written = file.write_all(program);
    drop(file);
    let result = written.and_then(|()| {
        let mut pin = std::fs::File::options()
            .read(true)
            .share_mode(1)
            .custom_flags(crate::paths::OPEN_REPARSE_POINT)
            .open(&path)?;
        let meta = pin.metadata()?;
        let mut expected = program;
        if !meta.is_file()
            || crate::paths::is_reparse(&meta)
            || meta.len() != program.len() as u64
            || crate::hashing::sha256_of(&mut pin)? != crate::hashing::sha256_of(&mut expected)?
        {
            return Err(io::Error::other("The SteamCMD verification file changed"));
        }
        let mut child = crate::process::windows_powershell()?
            .env("ARK_HUB_STEAM_CHECK", &path)
            .arg(VERIFY)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows timed out checking Valve's SteamCMD signature",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = child.wait_with_output()?;
        if !output.status.success() || output.stdout != b"verified" {
            return Err(io::Error::other(
                "Windows could not verify Valve's signature on SteamCMD. The existing installation was kept.",
            ));
        }
        Ok(())
    });
    cleanup_verification_file(&path, result)
}

#[cfg(any(windows, test))]
fn sweep_stale_steamcmd_checks(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name.strip_prefix(".steamcmd-").and_then(|rest| rest.strip_suffix(".exe")) else {
            continue;
        };
        if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && !crate::paths::is_reparse(&meta)) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(any(windows, test))]
fn cleanup_verification_file(path: &Path, result: io::Result<()>) -> io::Result<()> {
    for attempt in 0..=4 {
        match std::fs::remove_file(path) {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) if attempt < 4 && matches!(error.raw_os_error(), Some(32 | 33)) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) if result.is_ok() => {
                crate::engine::write_app_log(
                    "app",
                    &format!(
                        "Verified SteamCMD, but the temporary check file {} is still in use ({error}); it will be cleaned up later.",
                        path.display()
                    ),
                );
                break;
            }
            Err(_) => break,
        }
    }
    result
}

/// Check the PE image without starting the downloaded program. Require an x86
/// or x64 executable, complete sections and an entry point backed by code.
#[cfg(not(target_os = "linux"))]
fn windows_bootstrap(bytes: &[u8]) -> bool {
    let word = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
    let dword = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    if bytes.len() < 64 || !bytes.starts_with(b"MZ") {
        return false;
    }
    let Some(pe) = bytes.get(dword(&bytes[60..]) as usize..) else {
        return false;
    };
    if pe.len() < 24 || !pe.starts_with(b"PE\0\0") || word(&pe[22..]) & 0x2002 != 2 {
        return false; // Not an executable, or a DLL.
    }
    let count = word(&pe[6..]) as usize;
    let optional = word(&pe[20..]) as usize;
    if !(1..=96).contains(&count) || optional < 96 || pe.len() < 24 + optional + 40 * count {
        return false;
    }
    if !matches!((word(&pe[4..]), word(&pe[24..])), (0x14c, 0x10b) | (0x8664, 0x20b)) {
        return false;
    }
    let entry = dword(&pe[40..]);
    let mut code = false;
    for section in pe[24 + optional..].chunks_exact(40).take(count) {
        let start = dword(&section[12..]);
        let size = dword(&section[16..]);
        let offset = dword(&section[20..]);
        if u64::from(offset) + u64::from(size) > bytes.len() as u64 {
            return false;
        }
        code |= dword(&section[36..]) & 0x2000_0000 != 0 && entry.checked_sub(start).is_some_and(|distance| distance < size);
    }
    entry != 0 && code
}

/// Publish the launcher last, once all of the bootstrap's binaries are present.
#[cfg(target_os = "linux")]
const STEAMCMD_MEMBERS: [&str; 5] = [
    "linux32/steamcmd",
    "linux32/steamerrorreporter",
    "linux32/libstdc++.so.6",
    "linux32/crashhandler.so",
    "steamcmd.sh",
];

/// Never give tar a destination path. It can only stream the archive's listing
/// or one named file to our bounded reader, even if it contains links.
#[cfg(target_os = "linux")]
fn steamcmd_tar(archive: &mut std::fs::File, args: &[&str], limit: u64, output: &mut impl io::Write) -> io::Result<()> {
    use std::io::{Read, Seek};
    use std::process::Stdio;
    archive.rewind()?;
    let tar = ["/usr/bin/tar", "/bin/tar"]
        .into_iter()
        .find(|candidate| Path::new(candidate).is_file())
        .unwrap_or("tar");
    let mut child = std::process::Command::new(tar)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(["--gzip", "--file=-", "--no-recursion"])
        .args(args)
        .stdin(archive.try_clone()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let bytes = io::copy(&mut child.stdout.take().unwrap().take(limit + 1), output);
    if !matches!(&bytes, Ok(size) if (1..=limit).contains(size)) {
        let _ = child.kill();
        let _ = child.wait();
        bytes?;
        return Err(io::Error::other("An item in the SteamCMD download is empty or too large"));
    }
    if !child.wait()?.success() {
        return Err(io::Error::other("Could not unpack SteamCMD. Try downloading it again."));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn unpack_steamcmd(
    archive: &mut std::fs::File,
    private: &Path,
    stage: std::os::fd::BorrowedFd<'_>,
    root: std::os::fd::BorrowedFd<'_>,
) -> io::Result<()> {
    use crate::linux::fs::{child_dir, rename_replace, stat_at};
    use std::os::fd::AsFd;
    use std::os::unix::fs::OpenOptionsExt;
    let mut listing = Vec::new();
    steamcmd_tar(
        archive,
        &["--list", "--verbose", "--numeric-owner", "--quoting-style=escape"],
        4096,
        &mut listing,
    )?;
    let invalid = || io::Error::other("The SteamCMD download does not contain the expected files");
    let mut entries = [None; STEAMCMD_MEMBERS.len()];
    for line in std::str::from_utf8(&listing).map_err(|_| invalid())?.lines() {
        // GNU tar's C locale prints mode, owner/group, size, date, time and name.
        let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.len() != 6 {
            return Err(invalid());
        }
        let member = fields[5].strip_prefix("./").unwrap_or(fields[5]);
        if line.starts_with('d') && matches!(member, "" | "linux32/") {
            continue;
        }
        let index = STEAMCMD_MEMBERS.iter().position(|&name| name == member).ok_or_else(invalid)?;
        if !line.starts_with('-') || entries[index].replace(fields[5]).is_some() {
            return Err(invalid());
        }
    }
    // Require the full bootstrap so no old helper library can silently carry over.
    for (member, entry) in STEAMCMD_MEMBERS.into_iter().zip(entries) {
        let entry = entry.ok_or_else(invalid)?;
        let leaf = member.strip_prefix("linux32/").unwrap_or(member);
        let mut file = std::fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(private.join(leaf))?;
        steamcmd_tar(archive, &["--extract", "--to-stdout", "--", entry], 64 << 20, &mut file)?;
        file.sync_all()?;
    }
    let linux32 = child_dir(root, "linux32".as_ref(), true)?;
    let targets = STEAMCMD_MEMBERS.map(|member| match member.strip_prefix("linux32/") {
        Some(leaf) => (linux32.as_fd(), std::ffi::OsStr::new(leaf)),
        None => (root, std::ffi::OsStr::new(member)),
    });
    // Check the entire destination before replacing anything. Both parent
    // directories stay open and renameat never follows a destination link.
    for (parent, leaf) in targets {
        match stat_at(parent, leaf) {
            Ok(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFREG => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            _ => return Err(io::Error::other(format!("SteamCMD destination {leaf:?} is not a regular file"))),
        }
    }
    for (parent, leaf) in targets {
        rename_replace(stage, leaf, parent, leaf)?;
    }
    Ok(())
}

/// Measured on a server shaped folder: about twice as fast as one thread, and eight were no faster.
const COPY_THREADS: usize = 4;
/// Steam's own files in a server folder. These always come fresh from the download.
const STEAM_FILES: [&str; 11] = [
    "Manifest_DebugFiles_Win64.txt",
    "Manifest_NonUFSFiles_Win64.txt",
    "Manifest_UFSFiles_Win64.txt",
    "steamclient.dll",
    "steamclient64.dll",
    "steamwebrtc.dll",
    "steamwebrtc64.dll",
    "tier0_s.dll",
    "tier0_s64.dll",
    "vstdlib_s.dll",
    "vstdlib_s64.dll",
];
/// What Steam's record says when an app is fully installed.
const FULLY_INSTALLED: &str = "4";

/// What SteamCMD is doing right now, in plain words.
#[derive(Clone, Debug, PartialEq)]
pub struct Stage {
    pub phase: &'static str,
    pub percent: Option<f32>,
    pub done: u64,
    pub total: u64,
}

fn stage(phase: &'static str, percent: Option<f32>) -> Stage {
    Stage {
        phase,
        percent,
        done: 0,
        total: 0,
    }
}

fn state_name(words: &str) -> &'static str {
    match words {
        w if w.contains("download") => "Downloading",
        w if w.contains("verif") || w.contains("validat") => "Checking files",
        w if w.contains("preallocat") => "Making room on the drive",
        w if w.contains("commit") || w.contains("stag") => "Installing files",
        _ => "Preparing",
    }
}

/// Reads ` Update state (0x61) downloading, progress: 42.17 (5000 / 12000)`.
fn update_state(line: &str) -> Option<Stage> {
    let rest = line.split_once("Update state (")?.1;
    let (code, rest) = rest.split_once(')')?;
    if code == "0x0" {
        return None;
    }
    let (words, numbers) = rest.split_once(", progress: ")?;
    let (percent, bytes) = numbers.split_once(" (")?;
    let (done, total) = bytes.trim_end().trim_end_matches(')').split_once(" / ")?;
    Some(Stage {
        phase: state_name(words),
        percent: percent.trim().parse::<f32>().ok().map(|p| p.clamp(0.0, 100.0)),
        done: done.trim().parse().ok()?,
        total: total.trim().parse().ok()?,
    })
}

/// Turns one line of SteamCMD output into a stage, if it says what's happening.
pub fn stage_in(line: &str) -> Option<Stage> {
    if line.contains("Update state (") {
        return update_state(line);
    }
    if line.contains("Downloading update") {
        let percent = line.split_once('[')?.1.split_once('%')?.0.trim().parse().ok();
        return Some(stage("Updating SteamCMD", percent));
    }
    if line.contains("Logging in user") || line.contains("Connecting anonymously") {
        return Some(stage("Connecting to Steam", None));
    }
    if line.contains("Checking for available update") || line.contains("Verifying installation") {
        return Some(stage("Getting SteamCMD ready", None));
    }
    if line.contains("Waiting for client config") || line.contains("Waiting for user info") {
        return Some(stage("Connecting to Steam", None));
    }
    None
}

/// Rebuilds text lines from console output, which is full of cursor and colour codes.
#[derive(Default)]
pub struct Terminal {
    pending: Vec<u8>,
    /// Bytes, as a name outside ASCII spans several of them.
    line: Vec<u8>,
}

impl Terminal {
    const MAX_LINE: usize = 16 * 1024;
    const MAX_ESCAPE: usize = 4096;

    fn finish_line(&mut self, lines: &mut Vec<String>) {
        let text = String::from_utf8_lossy(&self.line);
        let text = text.trim_end();
        if !text.is_empty() {
            lines.push(text.to_string());
        }
        self.line.clear();
    }

    /// Length of the escape code at the start of `bytes`, or `None` if it isn't all here yet.
    fn escape(&mut self, bytes: &[u8], lines: &mut Vec<String>) -> Option<usize> {
        match bytes.get(1)? {
            b'[' => {
                let end = bytes.iter().skip(2).position(|b| (0x40..=0x7e).contains(b))? + 2;
                match bytes[end] {
                    // Moving to a new row ends the line; moving right stands for spaces.
                    b'H' | b'f' | b'E' => self.finish_line(lines),
                    b'C' if self.line.len() < Self::MAX_LINE => self.line.push(b' '),
                    _ => {}
                }
                Some(end + 1)
            }
            // A title, which can hold a path, ends at BEL or ESC \. Any other control character means its ending was lost.
            b']' => {
                let end = bytes.iter().skip(2).position(|b| *b < 0x20)? + 2;
                match bytes[end] {
                    7 => Some(end + 1),
                    0x1b => Some(if *bytes.get(end + 1)? == b'\\' { end + 2 } else { end }),
                    _ => Some(end),
                }
            }
            _ => Some(2),
        }
    }

    /// What's left once the output has ended: a last line with no line break after it.
    pub fn finish(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        self.pending.clear();
        self.finish_line(&mut lines);
        lines
    }

    /// Takes the next chunk of output and returns any lines it completed.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let data = std::mem::take(&mut self.pending);
        let mut lines = Vec::new();
        let mut at = 0;
        while at < data.len() {
            match data[at] {
                0x1b => match self.escape(&data[at..], &mut lines) {
                    Some(length) => at += length,
                    None => {
                        // Keep the escape prefix so subsequent chunks remain
                        // hidden until the end of an oversized window title.
                        let end = data.len().min(at + Self::MAX_ESCAPE);
                        self.pending = data[at..end].to_vec();
                        return lines;
                    }
                },
                b'\r' | b'\n' => {
                    self.finish_line(&mut lines);
                    at += 1;
                }
                byte => {
                    if byte >= 0x20 && self.line.len() < Self::MAX_LINE {
                        self.line.push(byte);
                    }
                    at += 1;
                }
            }
        }
        lines
    }
}

/// Removes Steam's half-finished download files, which can block an update.
pub fn delete_temp_files(folder: &Path) -> io::Result<()> {
    if folder.as_os_str().is_empty() {
        return Ok(());
    }
    let path = folder.join("steamapps");
    if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

/// How long a left over SteamCMD gets to end after it is told to.
#[cfg(not(target_os = "linux"))]
const LEFTOVER_WAIT: Duration = Duration::from_millis(5000);
/// A stuck process that won't die must not hold up an update forever.
#[cfg(any(test, not(target_os = "linux")))]
const LEFTOVER_MOST: u32 = 20;

/// Ends each process `find` reports until none is left, and says how many it ended. A process
/// that is found again straight after it was ended is given up on, not tried over and over.
#[cfg(any(test, not(target_os = "linux")))]
fn end_leftovers(mut find: impl FnMut() -> Option<u32>, mut end: impl FnMut(u32)) -> u32 {
    let mut ended: Vec<u32> = Vec::new();
    while let Some(pid) = find() {
        if ended.contains(&pid) || ended.len() as u32 >= LEFTOVER_MOST {
            break;
        }
        end(pid);
        ended.push(pid);
    }
    ended.len() as u32
}

/// Before a job, closes steamcmd.exe processes of this app's own SteamCMD that an earlier run
/// left behind (a crash, a closed app). Only that exact program is touched, and only a copy whose
/// parent has gone: one that something still running started, such as another tool using the same
/// SteamCMD, is left alone. The caller holds `STEAMCMD`, so none of them can belong to a job of
/// this app that is still going.
#[cfg(not(target_os = "linux"))]
fn clear_leftovers(steamcmd: &Path, log: &mut dyn FnMut(String)) {
    let ended = end_leftovers(
        || crate::process::find_orphaned(steamcmd),
        |pid| {
            if let Some(process) = crate::process::Process::open(pid) {
                process.kill();
                crate::process::wait_for(pid, LEFTOVER_WAIT);
            }
        },
    );
    if ended > 0 {
        log(format!("Closed {ended} SteamCMD left over from before"));
    }
}

const PUBLIC_BRANCH: &str = "public";

fn steam_arguments(args: impl IntoIterator<Item = String>) -> Vec<String> {
    #[cfg(target_os = "linux")]
    let prefix = ["+@sSteamCmdForcePlatformType".into(), "windows".into()];
    #[cfg(not(target_os = "linux"))]
    let prefix = [];
    prefix.into_iter().chain(args).collect()
}

fn install_dir_arg(folder: &Path) -> String {
    let raw = folder.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() || (trimmed.len() == 2 && trimmed.ends_with(':')) {
        raw.into_owned()
    } else {
        trimmed.to_owned()
    }
}

fn arguments(folder: &Path, validate: bool, beta: Option<&str>) -> Vec<String> {
    let mut args = steam_arguments([
        "+force_install_dir".to_string(),
        install_dir_arg(folder),
        "+login".into(),
        "anonymous".into(),
        "+app_update".into(),
        APP_ID.to_string(),
    ]);
    if let Some(beta) = beta {
        args.extend(["-beta".into(), beta.into()]);
    }
    if validate {
        args.push("validate".into());
    }
    args.push("+quit".into());
    args
}

/// What a SteamCMD line says about the update it was asked for: finished, failed, or neither.
/// "Success! App '2430930' fully installed.", "Success! App '2430930' already up to date." and
/// "Error! App '2430930' state is 0x6 after update job." are its endings; LinuxGSM also counts an
/// Error! line, in any case, as a failure whatever the exit code.
fn update_outcome(line: &str) -> Option<bool> {
    if line.to_lowercase().contains("error!") {
        Some(false)
    } else {
        (line.contains("fully installed") || line.contains("already up to date")).then_some(true)
    }
}

#[derive(Clone, Copy)]
enum UpdateCompletion {
    Installed,
    AlreadyCurrent,
}

/// When a SteamCMD run counts as stuck, and how long to leave it between tries.
struct Patience {
    /// With no line it hasn't printed before and no real reading or writing of files.
    still: Duration,
    /// With no line it hasn't printed before, it is said to be slow (`SLOW`). A job it is ended in after
    /// that isn't tried again, as that could take as long.
    slow: Duration,
    /// With no line it hasn't printed before, however much it reads and writes, as a run that goes
    /// round in circles does.
    repeating: Duration,
    /// Between the first two tries. Each later wait is longer by this, up to six times it.
    between: Duration,
}

/// SteamCMD prints its progress every 2 seconds. On the live server the longest silence in a 12 GB
/// download and check was 3 seconds, and the longest it printed one line for was 14. A stuck one can
/// print the same line for days (steamcommunity.com/discussions/forum/13/135511913389861541), so only
/// a line it hasn't printed yet counts, and a slow download's always differ by the bytes in them.
const PATIENCE: Patience = Patience {
    still: Duration::from_secs(15 * 60),
    slow: Duration::from_secs(60 * 60),
    repeating: Duration::from_secs(90 * 60),
    between: Duration::from_secs(5),
};
/// download_depot prints nothing between its first line and its last, however long it takes.
const DEPOT_PATIENCE: Patience = Patience {
    slow: Duration::MAX,
    repeating: Duration::MAX,
    ..PATIENCE
};
/// Given to a job's log once, while it runs, by a run that has printed nothing new for an hour.
pub const SLOW: &str = "SteamCMD is still running but has printed nothing new for an hour. If that lasts another half hour it is ended.";
/// Read and written in one `still` to count as working: far under what any drive does, and far over a
/// stuck run's own log files.
const WORKING: u64 = 16 << 20;
/// A job isn't tried again once this many of its runs got stuck, as a server may be down meanwhile.
const STUCK_TRIES: u32 = 2;

/// Why a run was ended as stuck, and whether the job may be tried again: not once it has held everyone up
/// for as long as `slow`.
struct Stuck {
    why: String,
    again: bool,
}

/// How a SteamCMD run is getting on.
struct Progress<'a> {
    patience: &'a Patience,
    seen: std::collections::HashSet<u64>,
    /// When it last printed something new, and when it last did that or used the drive.
    line: Instant,
    work: Instant,
    moved: u64,
    told_slow: bool,
    stuck: Option<Stuck>,
}

impl<'a> Progress<'a> {
    fn new(patience: &'a Patience, now: Instant) -> Self {
        Self {
            patience,
            seen: std::collections::HashSet::new(),
            line: now,
            work: now,
            moved: 0,
            told_slow: false,
            stuck: None,
        }
    }

    fn line(&mut self, line: &str, now: Instant) {
        use std::hash::{BuildHasher, RandomState};
        static HASHER: std::sync::OnceLock<RandomState> = std::sync::OnceLock::new();
        let digest = HASHER.get_or_init(RandomState::new).hash_one(line);
        if self.seen.len() >= 65_536 {
            self.seen.clear();
        }
        if self.seen.insert(digest) {
            (self.line, self.work) = (now, now);
        }
    }

    /// `moved` is all it has read and written so far.
    fn stuck(&mut self, moved: u64, now: Instant) -> bool {
        if moved.saturating_sub(self.moved) >= WORKING {
            (self.moved, self.work) = (moved, now);
        }
        let silent = now.saturating_duration_since(self.line);
        let why = if now.saturating_duration_since(self.work) >= self.patience.still {
            format!(
                "SteamCMD printed nothing new and hardly used the drive for {}, so it was ended",
                spell(self.patience.still)
            )
        } else if silent >= self.patience.repeating {
            format!(
                "SteamCMD printed nothing new for {}, so it was ended",
                spell(self.patience.repeating)
            )
        } else {
            return false;
        };
        self.stuck = Some(Stuck {
            why,
            again: silent < self.patience.slow,
        });
        true
    }

    /// True once, when it has printed nothing new for so long that someone should hear of it.
    fn newly_slow(&mut self, now: Instant) -> bool {
        now.saturating_duration_since(self.line) >= self.patience.slow && !std::mem::replace(&mut self.told_slow, true)
    }
}

fn spell(time: Duration) -> String {
    match time.as_secs() {
        seconds if seconds < 60 => format!("{seconds} seconds"),
        seconds if seconds < 7200 => in_minutes(time),
        seconds => format!("{} hours", seconds / 3600),
    }
}

/// The kind of error when Steam finished but the repair mark couldn't be removed.
const MARK_STAYED: io::ErrorKind = io::ErrorKind::ResourceBusy;

/// Whether a job failed because SteamCMD got stuck or the repair mark couldn't be removed, which says nothing against
/// the files it was working on.
pub fn hung(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::TimedOut | MARK_STAYED)
}

#[cfg(not(test))]
fn turn_of(_: &Path) -> &'static std::sync::Mutex<()> {
    &STEAMCMD
}

/// In tests each stand-in SteamCMD has a turn of its own, or every test that runs one would wait for all the others.
#[cfg(test)]
fn turn_of(steamcmd: &Path) -> &'static std::sync::Mutex<()> {
    type Turns = std::collections::HashMap<PathBuf, &'static std::sync::Mutex<()>>;
    static TURNS: std::sync::LazyLock<std::sync::Mutex<Turns>> = std::sync::LazyLock::new(Default::default);
    crate::engine::lock(&TURNS)
        .entry(steamcmd.to_path_buf())
        .or_insert_with(|| Box::leak(Box::default()))
}

/// Takes SteamCMD for one run, which Cancel can end the wait for.
fn steamcmd_turn(steamcmd: &Path, cancel: &AtomicBool, log: &mut dyn FnMut(String)) -> io::Result<std::sync::MutexGuard<'static, ()>> {
    let mut told = false;
    loop {
        match turn_of(steamcmd).try_lock() {
            Ok(turn) => return Ok(turn),
            Err(std::sync::TryLockError::Poisoned(turn)) => return Ok(turn.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if cancel.load(Ordering::Relaxed) => return Err(io::Error::other("cancelled")),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if !std::mem::replace(&mut told, true) {
            log("Waiting for another SteamCMD job".to_string());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Runs SteamCMD once, giving `line` each line before it is logged, to say whether it is SteamCMD's
/// ending. Returns why it got stuck, if it did: it is then ended with everything it started, and the next
/// job gets its turn. One that replaced itself is waited for until it has said its ending. `begin` is called
/// once it is this job's turn.
#[allow(clippy::too_many_arguments, reason = "Linux callers supply the depot lock they already own")]
fn run_steamcmd(
    steamcmd: &Path,
    #[cfg(target_os = "linux")] locked: &conpty::SteamcmdLock,
    args: &[String],
    cancel: &AtomicBool,
    patience: &Patience,
    begin: &mut dyn FnMut(),
    log: &mut dyn FnMut(String),
    mut line: impl FnMut(&str) -> bool,
) -> io::Result<Option<Stuck>> {
    use std::cell::{Cell, RefCell};
    /// How long with no output counts as all of it being in, once the program itself has exited.
    const QUIET: Duration = Duration::from_secs(1);
    /// How long what took its place then gets, after its ending, to write its records and go by itself.
    const SETTLE: Duration = Duration::from_secs(10);
    #[cfg(not(target_os = "linux"))]
    clear_leftovers(steamcmd, log);
    begin();
    let progress = RefCell::new(Progress::new(patience, Instant::now()));
    let (ended, heard) = (Cell::new(None::<Instant>), Cell::new(Instant::now()));
    let (terminal, log) = (RefCell::new(Terminal::default()), RefCell::new(log));
    let take = RefCell::new(|text: String| {
        progress.borrow_mut().line(&text, Instant::now());
        if line(&text) {
            ended.set(Some(Instant::now()));
        }
        (log.borrow_mut())(text);
    });
    let lines = |lines: Vec<String>| lines.into_iter().for_each(&mut *take.borrow_mut());
    let stop = |moved, exited| {
        // SteamCMD can end on its verdict with no line break after it.
        if exited && heard.get().elapsed() >= QUIET {
            lines(terminal.borrow_mut().finish());
        }
        if progress.borrow_mut().newly_slow(Instant::now()) {
            (log.borrow_mut())(SLOW.to_string());
        }
        (exited && ended.get().is_some_and(|at| at.elapsed() >= SETTLE)) || progress.borrow_mut().stuck(moved, Instant::now())
    };
    let receive = |bytes: &[u8]| {
        heard.set(Instant::now());
        lines(terminal.borrow_mut().feed(bytes));
    };
    #[cfg(target_os = "linux")]
    let result = locked.run(steamcmd, args, cancel, stop, receive);
    #[cfg(not(target_os = "linux"))]
    let result = conpty::run(steamcmd, args, steamcmd.parent().unwrap_or(Path::new(".")), cancel, stop, receive);
    lines(terminal.borrow_mut().finish());
    result?;
    let stuck = progress.borrow_mut().stuck.take();
    if let Some(stuck) = &stuck {
        (log.borrow_mut())(stuck.why.clone());
    }
    Ok(stuck)
}

/// Leaves SteamCMD alone for a while after a failed try, as Steam often needs a moment. Cancel ends it.
fn wait_between(attempt: u32, patience: &Patience, cancel: &AtomicBool) -> io::Result<()> {
    wait_or_cancel(patience.between * attempt.min(6), cancel)
}

fn wait_or_cancel(delay: Duration, cancel: &AtomicBool) -> io::Result<()> {
    let until = Instant::now() + delay;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
}

/// Whether a job is tried no more: after its `stuck_runs`th stuck run, the last of them `stuck`.
fn give_up(stuck: Option<&Stuck>, stuck_runs: u32) -> bool {
    stuck.is_some_and(|stuck| !stuck.again || stuck_runs >= STUCK_TRIES)
}

/// Runs the update once. Returns whether it finished and how it got stuck, noting what went wrong.
/// The last ending SteamCMD printed decides, as its exit code can be 0 after a failure. One with no
/// ending isn't finished.
#[allow(clippy::too_many_arguments)]
fn run_once(
    steamcmd: &Path,
    args: &[String],
    cancel: &AtomicBool,
    patience: &Patience,
    problem: &mut Option<io::Error>,
    begin: &mut dyn FnMut(),
    log: &mut dyn FnMut(String),
) -> io::Result<(Option<UpdateCompletion>, Option<Stuck>)> {
    let _turn = steamcmd_turn(steamcmd, cancel, log)?;
    #[cfg(target_os = "linux")]
    let locked = conpty::SteamcmdLock::acquire(steamcmd.parent().unwrap_or(Path::new(".")))?;
    let mut outcome = None;
    let mut completion = UpdateCompletion::Installed;
    let mut said = None;
    #[cfg(target_os = "linux")]
    let mut disk_space = None;
    #[cfg(target_os = "linux")]
    let content_log = ContentLog::before(steamcmd);
    #[cfg(target_os = "linux")]
    {
        *problem = None;
    }
    let stuck = run_steamcmd(
        steamcmd,
        #[cfg(target_os = "linux")]
        &locked,
        args,
        cancel,
        patience,
        begin,
        log,
        |line| {
            let ending = update_outcome(line);
            #[cfg(target_os = "linux")]
            if disk_space_failure(line) {
                disk_space = Some(line.to_string());
            }
            if let Some(finished) = ending {
                outcome = Some(finished);
                if finished {
                    completion = if line.contains("already up to date") {
                        UpdateCompletion::AlreadyCurrent
                    } else {
                        UpdateCompletion::Installed
                    };
                }
                said = (!finished).then(|| line.to_string()).or(said.take());
            }
            ending.is_some()
        },
    )?;
    #[cfg(target_os = "linux")]
    if outcome != Some(true) {
        if let Some(line) = disk_space.or_else(|| content_log.disk_space_failure()) {
            *problem = Some(steam_disk_full(&line));
            return Ok((None, stuck));
        }
    }
    if let Some(said) = said {
        *problem = Some(io::Error::other(said));
    } else if let Some(stuck) = stuck.as_ref().filter(|_| outcome.is_none()) {
        *problem = Some(io::Error::new(io::ErrorKind::TimedOut, stuck.why.clone()));
    } else if outcome.is_none() && problem.is_none() {
        *problem = Some(io::Error::other("SteamCMD ended without saying it finished"));
    }
    Ok(((outcome == Some(true)).then_some(completion), stuck))
}

#[cfg(test)]
fn update(steamcmd: &Path, folder: &Path, validate: bool, retries: u32, cancel: &AtomicBool, log: impl FnMut(String)) -> io::Result<()> {
    update_with(steamcmd, folder, validate, retries, cancel, &PATIENCE, log)
}

#[cfg(test)]
fn update_with(
    steamcmd: &Path,
    folder: &Path,
    validate: bool,
    retries: u32,
    cancel: &AtomicBool,
    patience: &Patience,
    log: impl FnMut(String),
) -> io::Result<()> {
    update_from(
        steamcmd,
        folder,
        &arguments(folder, validate, None),
        retries,
        cancel,
        patience,
        &mut || {},
        log,
    )
    .map(drop)
}

/// One of the game's lists. None if it can't be read or is too long to be one.
fn read_list(path: &Path) -> Option<String> {
    use io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(LIST_MOST + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LIST_MOST).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// The file a line of the game's lists names, unless it can't be one of the game's inside the install.
fn listed_name(line: &str) -> Option<&str> {
    let name = line.split('\t').next().unwrap_or_default().trim();
    let plain = !name.is_empty() && name.len() <= 1024 && !name.contains(|c: char| c.is_control() || "<>:\"|?*".contains(c));
    let inside = Path::new(name)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    let saved = Path::new(&name.to_lowercase()).starts_with(Path::new("shootergame").join("saved"));
    (plain && inside && !saved).then_some(name)
}

type GameFiles = std::collections::HashMap<PathBuf, Option<(u64, std::time::SystemTime)>>;

/// The size and time of each file Steam keeps in the install, going by the game's own lists, and None for one that
/// isn't there. What anything else writes there isn't in them. None if that can't be said, as without the lists.
fn game_files(folder: &Path) -> Option<GameFiles> {
    use io::ErrorKind::{InvalidFilename, NotADirectory, NotFound};
    let [loose, packed] = BUILD_LISTS.map(|list| read_list(&folder.join(list)));
    let (loose, packed, debug) = (loose?, packed?, read_list(&folder.join(STEAM_FILES[0])).unwrap_or_default());
    let mut names: Vec<PathBuf> = STEAM_FILES.iter().map(PathBuf::from).collect();
    names.extend(loose.lines().chain(debug.lines()).filter_map(listed_name).map(PathBuf::from));
    // The packed list names the files inside the .pak files too, which aren't on the drive.
    for pak in packed
        .lines()
        .filter_map(listed_name)
        .map(PathBuf::from)
        .filter(|path| path.extension().is_some_and(|kind| kind.eq_ignore_ascii_case("pak")))
    {
        names.extend([pak.with_extension("ucas"), pak.with_extension("utoc"), pak]);
    }
    // The game loads every one it finds there, listed or not.
    let paks = Path::new("ShooterGame").join("Content").join("Paks");
    match std::fs::read_dir(folder.join(&paks)) {
        Ok(entries) => {
            for entry in entries {
                names.push(paks.join(entry.ok()?.file_name()));
            }
        }
        Err(error) if error.kind() == NotFound => {}
        Err(_) => return None,
    }
    if names.len() > GAME_FILES_MOST {
        return None;
    }
    let mut found = GameFiles::new();
    for name in names {
        let seen = match std::fs::metadata(folder.join(&name)) {
            Ok(data) if data.is_file() => Some((data.len(), data.modified().ok()?)),
            Ok(_) => None,
            Err(error) if matches!(error.kind(), NotFound | NotADirectory | InvalidFilename) => None,
            Err(_) => return None,
        };
        found.insert(name, seen);
    }
    Some(found)
}

/// Updates the folder, marked for repair until that works, and says whether any of the game's files were touched: a try
/// that fails without that leaves it unmarked, as it was. That is seen on the drive, as SteamCMD prints a line every 2
/// seconds and takes a damaged file away before its first one about a file check, with its record still saying the app
/// is whole. Where it can't be seen, a try that got past the login counts, if there is a server program to start. Only
/// a file check puts such a file back, so a folder already marked gets one.
#[cfg(test)]
fn update_marked(
    steamcmd: &Path,
    folder: &Path,
    validate: bool,
    retries: u32,
    cancel: &AtomicBool,
    log: impl FnMut(String),
) -> (io::Result<()>, bool) {
    update_marked_with(steamcmd, folder, validate, retries, cancel, None, log, |_| Ok(()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BranchUpdate {
    Keep,
    SwitchToPublic,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn update_marked_for(
    steamcmd: &Path,
    folder: &Path,
    validate: bool,
    retries: u32,
    cancel: &AtomicBool,
    selection: BranchUpdate,
    recent_public: Option<BranchRelease>,
    log: impl FnMut(String),
) -> (io::Result<()>, bool) {
    let (branch, beta) = match update_branch(folder, selection) {
        Ok(target) => target,
        Err(error) => return (Err(error), false),
    };
    // Public installs can proceed when the first app-info answer is missing. A beta must be
    // known to be accessible before letting Steam change the install.
    let retries_before_download = if branch_is_public(&branch) { 0 } else { BUILD_RETRIES };
    // Reuse only a complete, recent build + depot answer. Below, a different installed
    // build still forces a fresh lookup before the manifest can be accepted.
    let known = recent_public.filter(|release| branch_is_public(&branch) && release.branch == branch);
    let release = match known.map_or_else(|| latest_release(steamcmd, &branch, retries_before_download, cancel), Ok) {
        Ok(release) => Some(release),
        Err(error) if !branch_is_public(&branch) => return (Err(error), false),
        Err(_) => None,
    };
    if cancel.load(Ordering::Relaxed) {
        return (Err(io::Error::other("cancelled")), false);
    }
    let mut log = log;
    let (result, touched) = update_marked_with(
        steamcmd,
        folder,
        validate,
        retries,
        cancel,
        beta.as_deref(),
        &mut log,
        |completion| {
            let text = read_manifest(folder).ok_or_else(|| io::Error::other("the download from Steam didn't finish"))?;
            let release = match release {
            Some(release) if vdf_at(&text, &["AppState", "buildid"]) == Some(&release.build) => release,
            _ => latest_release(steamcmd, &branch, BUILD_RETRIES, cancel).map_err(|error| {
                io::Error::other(format!(
                    "SteamCMD finished, but the installed build and depot could not be verified for branch {branch}. {error} Check the server files once Steam can report that release."
                ))
            })?,
        };
            verify_update(&text, &release, completion)
        },
    );
    #[cfg(target_os = "linux")]
    let result = result.and_then(|()| {
        use crate::linux::runner;
        runner::ensure(Path::new(runner::GAME_ROOT), cancel, &mut log)
            .map(drop)
            .map_err(|error| io::Error::new(error.kind(), format!("Could not prepare the game runner: {error}")))
    });
    (result, touched)
}

#[allow(clippy::too_many_arguments)]
fn update_marked_with(
    steamcmd: &Path,
    folder: &Path,
    validate: bool,
    retries: u32,
    cancel: &AtomicBool,
    beta: Option<&str>,
    mut log: impl FnMut(String),
    verify: impl FnOnce(UpdateCompletion) -> io::Result<()>,
) -> (io::Result<()>, bool) {
    let before = needs_repair(folder);
    if let Err(error) = if before { Ok(()) } else { mark_repair(folder) } {
        return (Err(error), false);
    }
    let program = || !matches!(folder.join(SERVER_PROGRAM).try_exists(), Ok(false));
    // Taken once SteamCMD is about to run, as the wait for its turn can be long. One that never ran touched nothing.
    let mut began = None;
    let mut past_login = false;
    let mut begin = || {
        began.get_or_insert_with(|| (game_files(folder), program()));
    };
    let result = update_from(
        steamcmd,
        folder,
        &arguments(folder, validate || before, beta),
        retries,
        cancel,
        &PATIENCE,
        &mut begin,
        |line| {
            past_login |= line.contains("Waiting for user info") || line.contains("Update state (");
            log(line);
        },
    );
    let stale_noop = matches!(&result, Ok(UpdateCompletion::AlreadyCurrent));
    let result = result.and_then(verify);
    let touched = began.is_some_and(|(files, had_program)| match (files, game_files(folder)) {
        (Some(files), Some(now)) => files != now,
        _ => !stale_noop && past_login && (had_program || program()),
    });
    if result.is_err() {
        if !(before || touched) {
            let _ = clear_repair(folder);
        }
        return (result, touched);
    }
    let cleared = clear_repair(folder).map_err(|error| {
        io::Error::new(
            MARK_STAYED,
            format!(
                "Steam finished, but the repair mark in {} couldn't be removed: {error}",
                folder.display()
            ),
        )
    });
    // Nothing the next server in line would fail at too.
    let touched = touched || cleared.is_err();
    (cleared, touched)
}

/// Runs the update, retrying because SteamCMD often fails on its first attempt. Every run ends by
/// itself: when it finishes, when `cancel` is set or when it stops getting anywhere (see `PATIENCE`).
/// `begin` is called just before each run, once SteamCMD is this job's.
#[allow(clippy::too_many_arguments)]
fn update_from(
    steamcmd: &Path,
    folder: &Path,
    args: &[String],
    retries: u32,
    cancel: &AtomicBool,
    patience: &Patience,
    begin: &mut dyn FnMut(),
    mut log: impl FnMut(String),
) -> io::Result<UpdateCompletion> {
    // SteamCMD only looks in steamapps, so records a cut-off copy left aside go back first.
    recover_records(folder)?;
    let (mut problem, mut stuck_runs) = (None, 0);
    #[cfg(target_os = "linux")]
    let mut refreshed = false;
    let attempts = retries.max(1);
    for attempt in 1..=attempts {
        let (finished, stuck) = run_once(steamcmd, args, cancel, patience, &mut problem, begin, &mut log)?;
        #[cfg(target_os = "linux")]
        let (finished, stuck) =
            if finished.is_none() && !cancel.load(Ordering::Relaxed) && !refreshed && missing_configuration(problem.as_ref()) {
                refreshed = true;
                log(format!(
                    "SteamCMD attempt {attempt} failed: Missing configuration. Retrying after refreshing app information."
                ));
                let mut refreshed_args = args.to_vec();
                if let Some(update) = args.iter().position(|arg| arg == "+app_update") {
                    refreshed_args.splice(update..update, ["+app_info_update".into(), "1".into()]);
                }
                run_once(steamcmd, &refreshed_args, cancel, patience, &mut problem, begin, &mut log)?
            } else {
                (finished, stuck)
            };
        if let Some(finished) = finished {
            return Ok(finished);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        log(format!("SteamCMD attempt {attempt} of {attempts} failed"));
        stuck_runs += u32::from(stuck.is_some());
        #[cfg(target_os = "linux")]
        if problem.as_ref().is_some_and(|error| error.kind() == io::ErrorKind::StorageFull) || missing_configuration(problem.as_ref()) {
            break;
        }
        if attempt == attempts || give_up(stuck.as_ref(), stuck_runs) {
            break;
        }
        wait_between(attempt, patience, cancel)?;
    }
    Err(problem.unwrap_or_else(|| io::Error::other("SteamCMD failed after every retry")))
}

#[cfg(target_os = "linux")]
fn missing_configuration(problem: Option<&io::Error>) -> bool {
    problem.is_some_and(|error| {
        error.kind() != io::ErrorKind::StorageFull && error.to_string().to_ascii_lowercase().contains("missing configuration")
    })
}

#[cfg(target_os = "linux")]
fn disk_space_failure(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    [
        "not enough disk space",
        "insufficient disk space",
        "no space left on device",
        "disk is full",
        "disk full",
    ]
    .iter()
    .any(|message| line.contains(message))
}

#[cfg(target_os = "linux")]
fn steam_disk_full(line: &str) -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, format!("SteamCMD ran out of disk space: {line}"))
}

/// Some versions only print a generic update state to the terminal and record the cause here.
#[cfg(target_os = "linux")]
struct ContentLog {
    path: PathBuf,
    before: Option<std::fs::Metadata>,
}

#[cfg(target_os = "linux")]
impl ContentLog {
    fn before(steamcmd: &Path) -> Self {
        let path = steamcmd.parent().unwrap_or(Path::new(".")).join("logs/content_log.txt");
        let before = path.metadata().ok();
        Self { path, before }
    }

    fn disk_space_failure(self) -> Option<String> {
        use std::io::{BufRead, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        let mut file = std::fs::File::open(self.path).ok()?;
        let now = file.metadata().ok()?;
        let offset = self
            .before
            .filter(|old| (old.dev(), old.ino()) == (now.dev(), now.ino()) && old.len() <= now.len())
            .map_or(0, |old| old.len());
        file.seek(SeekFrom::Start(offset.max(now.len().saturating_sub(1024 * 1024)))).ok()?;
        std::io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .find(|line| disk_space_failure(line))
    }
}

/// Tries after the first one when SteamCMD's answer has no build in it.
const BUILD_RETRIES: u32 = 2;
const BUILD_RETRY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Newest public build id, asked of Steam through SteamCMD. A first run can answer with an empty
/// `"<id>" { }` block while SteamCMD is still fetching the app info in the background, and a later run
/// finds it cached (ValveSoftware/steam-for-linux issue 11521, comment 2543501446), so an answer
/// without a build is asked for again. A SteamCMD that can't start or runs out of time isn't.
pub(crate) fn latest_app_info(steamcmd: &Path) -> Option<String> {
    ask_app_info(steamcmd, PUBLIC_BRANCH, BUILD_RETRIES, &AtomicBool::new(false), false, |text| {
        app_info_build(text, PUBLIC_BRANCH).map(|_| text.to_owned())
    })
}

pub(crate) fn app_info_build(text: &str, branch: &str) -> Option<String> {
    let block = branch_metadata(text, branch)?;
    if password_required(block) {
        return None;
    }
    digits(vdf_at(block, &["buildid"]))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BranchRelease {
    branch: String,
    pub(crate) build: String,
    pub(crate) depot: String,
}

fn latest_release(steamcmd: &Path, branch: &str, retries: u32, cancel: &AtomicBool) -> io::Result<BranchRelease> {
    if let Some(found) = ask_app_info(steamcmd, branch, retries, cancel, true, |text| parse_release(text, branch)) {
        return found;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::other("cancelled"));
    }
    let mut message = format!("Steam didn't publish the build and server depot for branch {branch}.");
    if !branch_is_public(branch) {
        message.push_str(" Password-protected Steam branches are unsupported.");
    }
    Err(io::Error::other(message))
}

fn ask_app_info<T>(
    steamcmd: &Path,
    branch: &str,
    retries: u32,
    cancel: &AtomicBool,
    wait: bool,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    let mut text = String::new();
    for attempt in 0..=retries {
        if attempt > 0 {
            // Waited out without the SteamCMD lock, so an update someone starts needn't wait for this.
            wait_or_cancel(BUILD_RETRY_WAIT, cancel).ok()?;
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        // Background checks end immediately when an update holds SteamCMD; update verification waits its turn.
        let _one = if wait {
            steamcmd_turn(steamcmd, cancel, &mut |_| {}).ok()?
        } else {
            match turn_of(steamcmd).try_lock() {
                Ok(one) => one,
                Err(std::sync::TryLockError::Poisoned(one)) => one.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return None,
            }
        };
        text = ask_build(steamcmd, cancel)?;
        if let Some(found) = parse(&text) {
            return Some(found);
        }
    }
    if retries > 0 {
        let start: String = text.chars().take(200).map(|c| if c.is_control() { ' ' } else { c }).collect();
        crate::engine::write_app_log(
            "app",
            &format!(
                "SteamCMD's answer didn't include the server release for branch {branch} after {} tries. It began: {start}",
                retries + 1
            ),
        );
    }
    None
}

/// One run of SteamCMD asking for the app info, and what it printed.
#[cfg(not(target_os = "linux"))]
fn ask_build(steamcmd: &Path, cancel: &AtomicBool) -> Option<String> {
    let mut child = crate::process::hidden(steamcmd)
        .args([
            "+login",
            "anonymous",
            "+app_info_update",
            "1",
            "+app_info_print",
            &APP_ID.to_string(),
            "+quit",
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| {
            crate::engine::write_app_log(
                "app",
                &format!("SteamCMD couldn't be started to look for a newer server build: {error}"),
            )
        })
        .ok()?;
    // Started through std, so it can't start paused; it gets its CPUs back straight away instead.
    #[cfg(windows)]
    crate::process::give_back_cpus(std::os::windows::io::AsRawHandle::as_raw_handle(&child));
    // SAFETY: the handle is the child's own, open for as long as `child` is, and `tree` is dropped first.
    #[cfg(windows)]
    let tree = unsafe { conpty::Tree::holding(std::os::windows::io::AsRawHandle::as_raw_handle(&child)) };
    let mut stdout = child.stdout.take()?;
    // The pipe is read on its own thread, or a long reply would block SteamCMD forever.
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = io::Read::read_to_end(&mut io::Read::take(&mut stdout, MAX_APP_INFO_BYTES as u64), &mut text);
        let _ = sent.send(text);
    });
    let deadline = std::time::Instant::now() + BUILD_CHECK_LIMIT;
    while child.try_wait().ok()?.is_none() {
        if cancel.load(Ordering::Relaxed) {
            #[cfg(windows)]
            tree.end();
            #[cfg(not(windows))]
            let _ = child.kill();
            return None;
        }
        if std::time::Instant::now() >= deadline {
            // Not waited for, as one Windows can't end must not keep SteamCMD's turn.
            #[cfg(windows)]
            tree.end();
            #[cfg(not(windows))]
            let _ = child.kill();
            crate::engine::write_app_log(
                "app",
                &format!(
                    "SteamCMD took over {} seconds to say the newest server build, so it was stopped.",
                    BUILD_CHECK_LIMIT.as_secs()
                ),
            );
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // A grandchild can keep the pipe open after SteamCMD is gone, and the lock mustn't wait on it.
    let text = received.recv_timeout(BUILD_READ_LIMIT).ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(target_os = "linux")]
fn build_arguments() -> Vec<String> {
    steam_arguments(
        [
            "+login",
            "anonymous",
            "+app_info_update",
            "1",
            "+app_info_print",
            &APP_ID.to_string(),
            "+quit",
        ]
        .map(String::from),
    )
}

#[cfg(target_os = "linux")]
fn ask_build(steamcmd: &Path, cancel: &AtomicBool) -> Option<String> {
    let deadline = Instant::now() + BUILD_CHECK_LIMIT;
    let mut text = Vec::new();
    conpty::run(
        steamcmd,
        &build_arguments(),
        steamcmd.parent().unwrap_or(Path::new(".")),
        cancel,
        |_, _| Instant::now() >= deadline,
        |bytes| {
            let room = MAX_APP_INFO_BYTES.saturating_sub(text.len());
            if room > 0 {
                text.extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
        },
    )
    .map_err(|error| crate::engine::write_app_log("app", &format!("SteamCMD could not look for a newer server build: {error}")))
    .ok()?;
    if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
        return None;
    }
    Some(String::from_utf8_lossy(&text).into_owned())
}

fn app_info(text: &str) -> &str {
    let app = format!("\"{APP_ID}\"");
    text.match_indices(&app)
        .find(|(at, key)| (*at == 0 || text[..*at].ends_with('\n')) && text[at + key.len()..].trim_start().starts_with('{'))
        .and_then(|(at, _)| vdf_at(&text[at..], &[&APP_ID.to_string()]))
        .unwrap_or(text)
}

fn branch_metadata<'a>(text: &'a str, branch: &str) -> Option<&'a str> {
    let app = app_info(text);
    vdf_at(app, &["depots", "branches", branch]).or_else(|| vdf_at(app, &["branches", branch]))
}

fn password_required(block: &str) -> bool {
    vdf_at(block, &["pwdrequired"]).is_some_and(|value| !value.is_empty() && value != "0")
}

fn digits(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned)
}

pub(crate) fn parse_release(text: &str, branch: &str) -> Option<io::Result<BranchRelease>> {
    let block = branch_metadata(text, branch)?;
    if password_required(block) {
        return Some(Err(io::Error::other(format!(
            "Branch {branch} is password protected. Password-protected Steam branches are unsupported."
        ))));
    }
    let build = digits(vdf_at(block, &["buildid"]))?;
    let depot = digits(vdf_at(
        app_info(text),
        &["depots", &DEPOT_ID.to_string(), "manifests", branch, "gid"],
    ))?;
    Some(Ok(BranchRelease {
        branch: branch.to_owned(),
        build,
        depot,
    }))
}

// Steam uses quoted KeyValues keys and values. Quoted braces in descriptions are text.
fn vdf_token<'a>(text: &mut &'a str) -> Option<&'a str> {
    loop {
        *text = text.trim_start();
        if !text.starts_with("//") {
            break;
        }
        *text = text.split_once('\n')?.1;
    }
    let end = match text.as_bytes().first()? {
        b'{' | b'}' => 1,
        b'"' => {
            let mut escaped = false;
            text[1..].bytes().position(|byte| {
                let end = byte == b'"' && !escaped;
                escaped = byte == b'\\' && !escaped;
                end
            })? + 2
        }
        _ => return None,
    };
    let (token, rest) = text.split_at(end);
    *text = rest;
    Some(token)
}

fn vdf_at<'a>(mut text: &'a str, path: &[&str]) -> Option<&'a str> {
    for wanted in path {
        text = loop {
            let key = vdf_token(&mut text)?.strip_prefix('"')?.strip_suffix('"')?;
            let value = vdf_token(&mut text)?;
            let value = if value == "{" {
                let body = text;
                let mut depth = 1;
                loop {
                    let before = text;
                    match vdf_token(&mut text)? {
                        "{" => depth += 1,
                        "}" => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break &body[..body.len() - before.len()];
                    }
                }
            } else {
                value.strip_prefix('"')?.strip_suffix('"')?
            };
            if key.eq_ignore_ascii_case(wanted) {
                break value;
            }
        };
    }
    Some(text)
}

#[cfg(test)]
fn parse_public_build(text: &str) -> Option<String> {
    app_info_build(text, PUBLIC_BRANCH)
}

/// What every server shares about GitHub: the last answer, and how long to leave it alone.
struct ApiCheck {
    latest: Option<(Instant, ApiRelease)>,
    paused: Option<(Instant, String)>,
}

/// What GitHub last said. `problem` is why an older answer is being used instead of a new one.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiRelease {
    pub version: String,
    url: String,
    /// What GitHub says the file's SHA-256 is, if it says.
    sha256: Option<String>,
    pub problem: Option<String>,
}

static API: std::sync::Mutex<ApiCheck> = std::sync::Mutex::new(ApiCheck {
    latest: None,
    paused: None,
});
/// Held while asking GitHub, so servers checking together make one request between them.
static API_ASKING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// How long GitHub wants left alone after a refusal: the time it names, or else a short wait.
fn github_wait(status: u16, retry_after: Option<&str>, reset: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Duration {
    let in_seconds = retry_after.and_then(|text| text.trim().parse::<i64>().ok());
    let on_date = || {
        retry_after
            .and_then(|text| chrono::DateTime::parse_from_rfc2822(text.trim()).ok())
            .map(|at| at.timestamp() - now.timestamp())
    };
    let until_reset = || {
        reset
            .filter(|_| matches!(status, 403 | 429))
            .and_then(|text| text.trim().parse::<i64>().ok())
            .map(|at| at - now.timestamp())
    };
    let named = in_seconds
        .or_else(on_date)
        .filter(|left| *left > 0)
        .or_else(|| until_reset().filter(|left| *left > 0));
    named
        .and_then(|left| u64::try_from(left.saturating_add(API_MARGIN)).ok())
        .map_or(API_RETRY, |seconds| Duration::from_secs(seconds).min(API_MAX_WAIT))
}

fn pause_deadline(now: Instant, wait: Duration) -> Instant {
    now.checked_add(wait.min(API_MAX_WAIT)).unwrap_or(now + API_RETRY)
}

fn in_minutes(wait: Duration) -> String {
    match wait.as_secs().div_ceil(60) {
        1 => "1 minute".to_string(),
        minutes => format!("{minutes} minutes"),
    }
}

/// Leaves GitHub alone for a while, and hands back the reason for showing. A longer wait already
/// running stays, as a dropped connection mustn't cut short a limit GitHub set.
fn pause_api(wait: Duration, problem: String) -> String {
    let until = pause_deadline(Instant::now(), wait);
    let mut check = crate::engine::lock(&API);
    match &check.paused {
        Some((longer, kept)) if *longer > until => kept.clone(),
        _ => {
            check.paused = Some((until, problem.clone()));
            problem
        }
    }
}

/// Why GitHub is being left alone right now.
fn api_paused() -> Option<String> {
    crate::engine::lock(&API)
        .paused
        .as_ref()
        .filter(|(until, _)| Instant::now() < *until)
        .map(|(_, problem)| problem.clone())
}

/// The last good answer however old, as a failure shouldn't hide a version already known.
fn failed_or_kept(problem: String) -> Result<ApiRelease, String> {
    match crate::engine::lock(&API).latest.as_ref() {
        Some((_, release)) => Ok(ApiRelease {
            problem: Some(problem),
            ..release.clone()
        }),
        None => Err(problem),
    }
}

/// The answer, when GitHub doesn't need asking.
fn known_api_release() -> Option<Result<ApiRelease, String>> {
    let fresh = crate::engine::lock(&API)
        .latest
        .as_ref()
        .filter(|(at, _)| at.elapsed() < API_FRESH)
        .map(|(_, release)| release.clone());
    fresh.map(Ok).or_else(|| api_paused().map(failed_or_kept))
}

/// How long until the next look at GitHub is worth making.
pub fn api_retry_in() -> Duration {
    let left = crate::engine::lock(&API)
        .paused
        .as_ref()
        .map(|(until, _)| until.saturating_duration_since(Instant::now()));
    left.filter(|wait| !wait.is_zero()).unwrap_or(API_RETRY)
}

/// The version and zip in GitHub's answer. One without both counts as a failure.
fn read_release(release: &serde_json::Value) -> Result<ApiRelease, String> {
    let version = release["tag_name"].as_str().map_or("", str::trim);
    if version.is_empty() {
        return Err("GitHub's answer gave no ArkAPI version.".to_string());
    }
    let assets = release["assets"].as_array().map_or(&[][..], Vec::as_slice);
    let zip = assets.iter().find_map(|asset| {
        asset["browser_download_url"]
            .as_str()
            .filter(|url| url.starts_with(API_DOWNLOADS) && url.ends_with(".zip"))
            .map(|url| (url, asset))
    });
    let (url, asset) = zip.ok_or("GitHub's answer gave no ArkAPI file to download.")?;
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("GitHub didn't provide a valid checksum for the ArkAPI download.")?;
    Ok(ApiRelease {
        version: version.to_string(),
        url: url.to_string(),
        sha256: Some(sha256.to_ascii_lowercase()),
        problem: None,
    })
}

fn latest_api_release() -> Result<ApiRelease, String> {
    let answer = crate::net::http()
        .get(API_RELEASE_URL)
        .header("User-Agent", "ark-server-hub")
        .header("Accept", "application/vnd.github+json")
        .config()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .call();
    let mut response = answer.map_err(|error| {
        pause_api(
            API_RETRY,
            format!(
                "Couldn't reach GitHub to check ArkAPI: {error}. It will be tried again in {}.",
                in_minutes(API_RETRY)
            ),
        )
    })?;
    let status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let (retry_after, reset, left) = (header("retry-after"), header("x-ratelimit-reset"), header("x-ratelimit-remaining"));
    if !(200..300).contains(&status) {
        let wait = github_wait(status, retry_after.as_deref(), reset.as_deref(), chrono::Utc::now());
        return Err(pause_api(
            wait,
            format!(
                "GitHub refused the ArkAPI check (error {status}). It will be tried again in {}.",
                in_minutes(wait)
            ),
        ));
    }
    if let Some(left) = left
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|left| *left <= API_LOW_LIMIT)
    {
        crate::engine::write_app_log(
            "ArkAPI",
            &format!("GitHub will answer this PC {left} more times before its limit resets."),
        );
    }
    let release: serde_json::Value = response
        .body_mut()
        .read_json()
        .map_err(|error| pause_api(API_RETRY, format!("GitHub's answer about ArkAPI couldn't be read: {error}")))?;
    read_release(&release).map_err(|problem| pause_api(API_RETRY, problem))
}

/// The newest Ark Server API release. Asks GitHub at most every 30 minutes, however many servers
/// want to know, and not at all while it has asked to be left alone.
pub fn api_release() -> Result<ApiRelease, String> {
    if let Some(answer) = known_api_release() {
        return answer;
    }
    let _asking = crate::engine::lock(&API_ASKING);
    // Another server may have just asked.
    if let Some(answer) = known_api_release() {
        return answer;
    }
    match latest_api_release() {
        Ok(release) => {
            let mut check = crate::engine::lock(&API);
            check.latest = Some((Instant::now(), release.clone()));
            check.paused = None;
            Ok(release)
        }
        Err(problem) => failed_or_kept(problem),
    }
}

/// A temp file name no other install in this process or another one shares.
fn unique_zip_name() -> String {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| t.as_nanos());
    format!(
        "asa-api-{}-{}-{stamp}.zip",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A download kept for exactly one update, including its countdown. Recheck the
/// pinned digest before shutdown and before writing to the server's installation.
pub(crate) struct PreparedApi {
    ownership: Option<String>,
    path: PathBuf,
    digest: String,
    pub(crate) version: String,
}

impl Drop for PreparedApi {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl PreparedApi {
    #[cfg(all(test, windows))]
    pub(crate) fn test_update() -> Self {
        let (root, _, archive) = tests::api_fixture("api-stop-token");
        let release = ApiRelease {
            version: "2.11".into(),
            url: String::new(),
            sha256: None,
            problem: None,
        };
        let ready = Self::read(&release, std::fs::File::open(archive).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(root);
        ready
    }

    pub(crate) fn download(release: &ApiRelease) -> Result<Self, String> {
        if let Some(problem) = &release.problem {
            return Err(problem.clone());
        }
        if release.sha256.is_none() || !release.url.starts_with(API_DOWNLOADS) {
            return Err("The ArkAPI download needs a verified release link and checksum.".into());
        }
        let mut response = crate::net::asset_get(
            &release.url,
            |host| {
                matches!(
                    host,
                    "github.com" | "release-assets.githubusercontent.com" | "objects.githubusercontent.com"
                )
            },
            Duration::from_secs(30 * 60),
        )?;
        Self::read(release, response.body_mut().with_config().limit(MAX_DOWNLOAD).reader())
    }

    fn read(release: &ApiRelease, mut source: impl io::Read) -> Result<Self, String> {
        if let Some(problem) = &release.problem {
            return Err(problem.clone());
        }
        let path = std::env::temp_dir().join(unique_zip_name());
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| e.to_string())?;
        let mut ready = Self {
            ownership: None,
            path,
            version: release.version.clone(),
            digest: String::new(),
        };
        let (digest, size) = crate::hashing::copy_hashed(&mut source, &mut file, MAX_DOWNLOAD, |_| {}).map_err(|error| match error {
            crate::hashing::CopyError::Read(error, _) | crate::hashing::CopyError::Write(error) => error.to_string(),
        })?;
        if size > MAX_DOWNLOAD {
            return Err("The ArkAPI download is too large.".into());
        }
        ready.digest = digest;
        if release.sha256.as_ref().is_some_and(|hash| hash != &ready.digest) {
            return Err("The ArkAPI download didn't match GitHub's checksum".into());
        }
        validate_api_archive(file).map_err(|e| e.to_string())?;
        Ok(ready)
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        check_download(&self.path, &self.digest).map(drop)
    }

    pub(crate) fn bind(mut self, win64: &Path) -> Result<Self, String> {
        let _lock = crate::plugins::lock(win64)?;
        self.ownership = Some(plugin_ownership(win64)?);
        Ok(self)
    }

    pub(crate) fn check_ownership(&self, win64: &Path) -> Result<(), String> {
        let _lock = crate::plugins::lock(win64)?;
        if let Some(expected) = &self.ownership {
            if &plugin_ownership(win64)? != expected {
                return Err("Plugin ownership changed during preparation. Check for updates again.".into());
            }
        }
        Ok(())
    }

    pub(crate) fn install(&self, win64: &Path) -> Result<String, String> {
        let verified = check_download(&self.path, &self.digest)?;
        unpack_api_file(verified, win64, self.ownership.as_deref()).map_err(|e| e.to_string())?;
        Ok(self.version.clone())
    }
}

/// Read every member through its CRC check before a healthy server is stopped.
fn validate_api_archive(file: std::fs::File) -> io::Result<()> {
    use io::Read;
    let mut zip = zip::ZipArchive::new(file)?;
    if zip.has_duplicate_names() {
        return Err(io::Error::other("Duplicate file names in the ArkAPI download"));
    }
    let mut names = std::collections::HashSet::new();
    let mut remaining = MAX_DOWNLOAD * 4;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.name()?.replace('\\', "/").to_ascii_lowercase();
        if entry.enclosed_name().is_none()
            || name.starts_with(".hub-")
            || name.contains(':')
            || entry.is_symlink()
            || name
                .trim_end_matches('/')
                .split('/')
                .any(|part| !crate::paths::valid_transfer_component(part))
        {
            return Err(io::Error::other("Unsafe path in the ArkAPI download"));
        }
        if entry.is_dir() {
            continue;
        }
        if !names.insert(name.clone())
            || entry.size() > remaining
            || (matches!(name.as_str(), "asaapiloader.exe" | "arkapi/asaapi.dll") && entry.size() == 0)
        {
            return Err(io::Error::other("Invalid or oversized ArkAPI download"));
        }
        let copied = io::copy(&mut entry.by_ref().take(remaining + 1), &mut io::sink())?;
        if copied != entry.size() {
            return Err(io::Error::other("Incomplete ArkAPI download"));
        }
        remaining -= copied;
    }
    if !names.contains("asaapiloader.exe") || !names.contains("arkapi/asaapi.dll") {
        return Err(io::Error::other("The ArkAPI download lacks the loader or API library"));
    }
    Ok(())
}

pub fn install_server_api(win64: &Path) -> Result<String, String> {
    PreparedApi::download(&api_release()?)?.install(win64)
}

/// Check and unpack from the same handle so a path replacement cannot change the archive.
fn check_download(path: &Path, expected: &str) -> Result<std::fs::File, String> {
    let mut file = crate::ini::open_for_verification(path).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() > MAX_DOWNLOAD {
        return Err("The ArkAPI download is too large.".into());
    }
    let found = crate::hashing::sha256_of(&mut file).map_err(|e| e.to_string())?.0;
    if found == expected {
        Ok(file)
    } else {
        Err("the download isn't the file GitHub lists, so it wasn't used".to_string())
    }
}

/// An API install's own folder in Win64: this, then a random 16-digit hex id. The release is unpacked
/// into its `new`, the files it replaces are set aside in its `old`, and its plan is there only from just
/// before the first file is moved until the last one is, so one that has it was cut off halfway.
const API_STAGE: &str = ".hub-api-";
const API_PLAN: &str = "plan.json";

/// Puts a whole release in place or none of it. One cut off halfway is put back by `recover_server_api`.
#[cfg(all(test, windows))]
fn unpack_api(zip: &Path, win64: &Path) -> io::Result<()> {
    unpack_api_file(std::fs::File::open(zip)?, win64, None)
}

fn plugin_ownership(win64: &Path) -> Result<String, String> {
    crate::plugins::managed_names(win64)?;
    match crate::ini::read_local(&win64.join(".hub-plugins/manifest.json")) {
        Ok(bytes) => Ok(crate::host::sha256_hex(&bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn reserved_api_path(name: &str, managed: &[String]) -> bool {
    let mut parts = name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".");
    let Some(root) = parts.next() else { return true };
    root.to_ascii_lowercase().starts_with(".hub-")
        || (root.eq_ignore_ascii_case("ArkApi")
            && parts.next().is_some_and(|p| p.eq_ignore_ascii_case("Plugins"))
            && parts
                .next()
                .is_some_and(|p| managed.iter().any(|name| name.eq_ignore_ascii_case(p))))
}

fn unpack_api_file(zip: std::fs::File, win64: &Path, ownership: Option<&str>) -> io::Result<()> {
    crate::paths::reject_reparse_root(win64)?;
    std::fs::create_dir_all(win64)?;
    crate::paths::reject_reparse_root(win64)?;
    let _lock = crate::plugins::lock(win64).map_err(io::Error::other)?;
    recover_server_api(win64)?;
    crate::plugins::recover(win64).map_err(io::Error::other)?;
    if let Some(expected) = ownership {
        if plugin_ownership(win64).map_err(io::Error::other)? != expected {
            return Err(io::Error::other("Plugin ownership changed after preparing this update"));
        }
    }
    let managed = crate::plugins::managed_names(win64).map_err(io::Error::other)?;
    let stage = win64.join(format!("{API_STAGE}{}", crate::config::new_id()));
    std::fs::create_dir(&stage)?;
    let swapped = crate::backup::extract_file(zip, &stage.join("new"), |name| {
        reserved_api_path(name, &managed) || keeps_own_settings(win64, name)
    })
    .and_then(|()| swap_api(&stage, win64));
    let Err(error) = swapped else {
        // What was replaced can still be in use, so a later install or start clears it.
        let _ = std::fs::remove_dir_all(&stage);
        return Ok(());
    };
    match undo_api(&stage, win64) {
        Ok(()) => Err(error),
        Err(undo) => Err(io::Error::other(format!(
            "{error}. The files it had replaced couldn't all be put back ({undo}), so a start with the API waits until they are"
        ))),
    }
}

#[cfg(test)]
thread_local! {
    /// Makes every rename here answer as one to another drive does.
    static OTHER_DRIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A rename refused because the target is on another drive: Windows' ERROR_NOT_SAME_DEVICE and Linux's
/// EXDEV. Linux's error 17 is EEXIST, a different failure that must not turn into a copy.
fn other_drive(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if OTHER_DRIVE.get() {
        return Err(io::ErrorKind::CrossesDevices.into());
    }
    std::fs::rename(from, to)
}

/// Moves one file of an API install, by copying it where its folder is a link to another drive. The copy is
/// whole under its name before its source goes, so being cut off leaves both, never half of one.
fn move_file(from: &Path, to: &Path, target: &Path) -> io::Result<()> {
    let copy = || {
        crate::config::atomic_write_with(to, |file| io::copy(&mut std::fs::File::open(from)?, file).map(|_| ()))?;
        std::fs::remove_file(from)
    };
    let moved = rename(from, to).or_else(|error| if other_drive(&error) { copy() } else { Err(error) });
    moved.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "{} couldn't be replaced ({error}). It may be in use, or its folder a link to another drive",
                target.display()
            ),
        )
    })
}

/// Whether both files are there and hold the same.
fn same_contents(a: &Path, b: &Path) -> bool {
    matches!((std::fs::read(a), std::fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

/// Moves every unpacked file into place, the ones already there aside first.
fn swap_api(stage: &Path, win64: &Path) -> io::Result<()> {
    let (new, old) = (stage.join("new"), stage.join("old"));
    let mut plan = Plan::default();
    if new.is_dir() {
        plan_folder(&new, Path::new(""), &[], false, &AtomicBool::new(false), &mut plan)?;
    }
    if plan.jobs.is_empty() {
        return Err(io::Error::other("the download has no files in it"));
    }
    let files: Vec<(PathBuf, bool)> = plan
        .jobs
        .into_iter()
        .map(|job| {
            let there = std::fs::symlink_metadata(win64.join(&job.to)).is_ok();
            (job.to, there)
        })
        .collect();
    crate::config::atomic_write(&stage.join(API_PLAN), &serde_json::to_vec(&files)?)?;
    for (file, there) in &files {
        let (target, aside) = (win64.join(file), old.join(file));
        crate::paths::ensure_inside(&target, win64)?;
        if *there {
            crate::paths::reject_reparse_root(&target)?;
            std::fs::create_dir_all(aside.parent().unwrap_or(&old))?;
            move_file(&target, &aside, &target)?;
        }
        std::fs::create_dir_all(target.parent().unwrap_or(win64))?;
        crate::paths::ensure_inside(&target, win64)?;
        move_file(&new.join(file), &target, &target)?;
    }
    std::fs::remove_file(stage.join(API_PLAN))
}

/// Puts back every file a cut-off install moved aside and takes out those it added, then clears its folder.
fn undo_api(stage: &Path, win64: &Path) -> io::Result<()> {
    crate::paths::reject_reparse_root(stage)?;
    let plan = match std::fs::read(stage.join(API_PLAN)) {
        Ok(plan) => plan,
        // Nothing was moved yet, or all of it was.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let _ = std::fs::remove_dir_all(stage);
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let files: Vec<(PathBuf, bool)> = serde_json::from_slice(&plan)?;
    for (file, there) in files.iter().rev() {
        if !file.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
            return Err(io::Error::other(format!("{} isn't a file of an API install", file.display())));
        }
        let (target, aside, new) = (win64.join(file), stage.join("old").join(file), stage.join("new").join(file));
        crate::paths::ensure_inside(&target, win64)?;
        if std::fs::symlink_metadata(&aside).is_ok() {
            // Copied aside and not taken away yet: the original is still in place, and may be in use.
            if !same_contents(&aside, &target) {
                move_file(&aside, &target, &target)?;
            }
        } else if !there
            && std::fs::symlink_metadata(&target).is_ok()
            && (std::fs::symlink_metadata(&new).is_err() || same_contents(&new, &target))
        {
            std::fs::remove_file(&target)?;
        }
    }
    std::fs::remove_file(stage.join(API_PLAN))?;
    let _ = std::fs::remove_dir_all(stage);
    Ok(())
}

/// Puts right any API install in `win64` that was cut off halfway, so a start never loads a mix of two
/// releases. Err while one can't be.
pub fn recover_server_api(win64: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(win64) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let ours = |name: &str| {
        name.strip_prefix(API_STAGE)
            .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(ours) && entry.file_type()?.is_dir() {
            undo_api(&entry.path(), win64)?;
        }
    }
    Ok(())
}

/// An update leaves the server's own API and plugin settings (each config.json) as they are. Only one
/// that isn't there yet comes from the zip; PluginInfo.json and the programs are always replaced.
fn keeps_own_settings(win64: &Path, name: &str) -> bool {
    let settings = Path::new(name)
        .file_name()
        .is_some_and(|file| file.eq_ignore_ascii_case("config.json"));
    settings && win64.join(name).is_file()
}

/// Removes the Ark Server API and its plugins.
pub fn remove_server_api(win64: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(win64).is_ok() {
        crate::paths::reject_reparse_root(win64)?;
    }
    let loader = win64.join("AsaApiLoader.exe");
    match std::fs::symlink_metadata(&loader) {
        Ok(meta) => {
            if crate::paths::is_reparse(&meta) {
                return Err(io::Error::other("Cannot remove a linked AsaApiLoader.exe"));
            }
            crate::paths::ensure_inside(&loader, win64)?;
            if meta.is_file() {
                std::fs::remove_file(loader)?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let folder = win64.join("ArkApi");
    match std::fs::symlink_metadata(&folder) {
        Ok(meta) => {
            if crate::paths::is_reparse(&meta) {
                return Err(io::Error::other("Cannot remove a linked ArkApi folder"));
            }
            crate::paths::ensure_inside(&folder, win64)?;
            if meta.is_dir() {
                std::fs::remove_dir_all(folder)?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

/// One file that has to reach the server.
struct CopyJob {
    from: PathBuf,
    to: PathBuf,
    size: u64,
    previous: u64,
}

/// What a copy has to do: the files, the folders with nothing in them, which no file brings along, and
/// the folder junctions and links it came to, which are never followed.
#[derive(Default)]
struct Plan {
    jobs: Vec<CopyJob>,
    empty: Vec<PathBuf>,
    links: Vec<PathBuf>,
}

/// On Windows a directory listing includes sizes and dates, even on a network share.
/// Keep one directory at a time and fall back to a direct lookup for case differences.
fn plan_folder(from: &Path, to: &Path, skip: &[PathBuf], smart: bool, cancel: &AtomicBool, plan: &mut Plan) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::other("cancelled"));
    }
    let inspect = to.is_absolute();
    let target_exists = if inspect {
        match std::fs::symlink_metadata(to) {
            Ok(meta) if crate::paths::is_reparse(&meta) => {
                return Err(io::Error::other(format!("{} is a redirected folder", to.display())))
            }
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        }
    } else {
        false
    };
    #[cfg(windows)]
    let listing = std::cell::OnceCell::new();
    let mut empty = true;
    for entry in std::fs::read_dir(from)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let entry = entry?;
        empty = false;
        let name = entry.file_name();
        let (source, target) = (entry.path(), to.join(&name));
        // Windows ignores case, so Saved in any case is still the server's saved data.
        let kind = entry.file_type()?;
        if excluded_from_copy(&source, kind.is_file(), skip) || managed_copy_target(&target, kind.is_file())? {
            continue;
        }
        let metadata = entry.metadata()?;
        if crate::paths::is_reparse(&metadata) || !(kind.is_file() || kind.is_dir()) {
            plan.links.push(source);
        } else if kind.is_dir() {
            plan_folder(&source, &target, skip, smart, cancel, plan)?;
        } else {
            let existing = if target_exists {
                #[cfg(windows)]
                let cached = listing
                    .get_or_init(|| {
                        std::fs::read_dir(to)
                            .into_iter()
                            .flatten()
                            .map_while(Result::ok)
                            .take_while(|_| !cancel.load(Ordering::Relaxed))
                            .filter_map(|item| Some((item.file_name(), item.metadata().ok()?)))
                            .collect::<std::collections::HashMap<_, _>>()
                    })
                    .get(&name)
                    .cloned();
                #[cfg(not(windows))]
                let cached = None;
                cached.or_else(|| std::fs::symlink_metadata(&target).ok())
            } else {
                None
            };
            let steam_file = STEAM_FILES.iter().any(|record| name.eq_ignore_ascii_case(record));
            let regular = existing.as_ref().filter(|m| m.is_file() && !crate::paths::is_reparse(m));
            if !smart || steam_file || regular.is_none_or(|old| needs_copy(&metadata, old)) {
                plan.jobs.push(CopyJob {
                    from: source,
                    to: target,
                    size: metadata.len(),
                    previous: regular.map_or(0, |m| m.len()),
                });
            }
        }
    }
    if empty {
        plan.empty.push(to.to_path_buf());
    }
    Ok(())
}

/// The game files, biggest first so one huge file can't run alone at the end, then Steam's own
/// records. Those are kept apart because they say which build a server has.
fn plan_copy(cache: &Path, folder: &Path, records_to: &Path, smart: bool, cancel: &AtomicBool) -> io::Result<(Plan, Plan)> {
    let records = cache.join("steamapps");
    crate::paths::reject_reparse_root(&records)?;
    let skip = [cache.join("ShooterGame").join("Saved"), records.clone(), cache.join(CACHE_MARK)];
    let mut game = Plan::default();
    plan_folder(cache, folder, &skip, smart, cancel, &mut game)?;
    game.jobs.sort_by_key(|job| std::cmp::Reverse(job.size));
    let mut steam = Plan::default();
    if records.is_dir() {
        plan_folder(&records, records_to, &skip, false, cancel, &mut steam)?;
    }
    Ok((game, steam))
}

pub(crate) const CACHE_MARK: &str = ".hub-steam-cache";

fn needs_copy(source: &std::fs::Metadata, existing: &std::fs::Metadata) -> bool {
    existing.len() != source.len() || !matches!((existing.modified(), source.modified()), (Ok(a), Ok(b)) if a >= b)
}

/// Goes through a temporary name: a half written file with the right size would look finished
/// to smart copy, and would never be replaced.
fn copy_file(job: &CopyJob) -> io::Result<()> {
    let mut source = std::fs::File::open(&job.from)?;
    let modified = source.metadata()?.modified()?;
    crate::config::atomic_write_with(&job.to, |file| {
        if io::copy(&mut source, file)? != job.size {
            return Err(io::Error::other("The source file changed during the copy"));
        }
        // Smart Copy compares these stamps; assigning the time of this copy would mask updates.
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
    })
}

/// Copies a folder into another, replacing what's there. Returns which files failed and why. Steam's
/// records go last and only if everything else worked, as they say which build is installed. A source
/// with a folder junction or link in it is refused before anything is copied, as the copy follows none.
pub fn copy_install(from: &Path, to: &Path, skip: &[PathBuf], cancel: &AtomicBool, progress: impl FnMut(Stage)) -> io::Result<Vec<String>> {
    // The walker excludes managed plugins and private files. Keep the source
    // manifest stable while it decides which directories belong to plugins.
    let win64 = from.join("ShooterGame/Binaries/Win64");
    let store = crate::plugins::lifecycle_guard(&win64).map_err(io::Error::other)?;
    let failures = copy_folder_with(from, to, skip, |_| true, false, cancel, progress)?;
    if let Some(store) = store {
        store.rescan(&win64).map_err(io::Error::other)?;
    } else if crate::plugins::lifecycle_guard(&win64).map_err(io::Error::other)?.is_some() {
        return Err(io::Error::other(
            "A plugin store appeared during the copy. Review Server plugins and try again.",
        ));
    }
    Ok(failures)
}

/// As `copy_install`, returning only how many files failed.
#[cfg(test)]
pub fn copy_folder(from: &Path, to: &Path, skip: &[PathBuf], cancel: &AtomicBool, progress: impl FnMut(Stage)) -> io::Result<usize> {
    copy_folder_replacing(from, to, skip, |_| true, cancel, progress)
}

/// As `copy_install`, but returns only how many files failed, and copies nothing at all when the copy, as planned now, would replace a file
/// `may_replace` refuses, such as one that appeared after the backup made for it.
pub fn copy_folder_replacing(
    from: &Path,
    to: &Path,
    skip: &[PathBuf],
    may_replace: impl Fn(&Path) -> bool,
    cancel: &AtomicBool,
    progress: impl FnMut(Stage),
) -> io::Result<usize> {
    copy_folder_with(from, to, skip, may_replace, false, cancel, progress).map(|failed| failed.len())
}

/// The repair mark around a copy into a live install: written before the first file is replaced, and
/// taken away again only when not one file was (an empty one counts) and it wasn't there before.
struct CopyMark {
    folder: PathBuf,
    before: bool,
    on: bool,
}

impl CopyMark {
    fn begin(folder: &Path, wanted: bool) -> io::Result<Self> {
        let before = needs_repair(folder);
        if wanted && !before {
            mark_repair(folder)?;
        }
        Ok(Self {
            folder: folder.to_path_buf(),
            before,
            on: wanted,
        })
    }

    /// Ends the copy, with how many files it replaced.
    fn end(&self, copied: usize) {
        if self.on && !self.before && copied == 0 {
            let _ = clear_repair(&self.folder);
        }
    }
}

/// As `copy_folder_replacing`; with `build`, `from` is a whole game build: the install's repair mark covers the
/// copy (see `CopyMark`), and the files only the build it replaces had are taken out.
#[allow(clippy::too_many_arguments)]
fn copy_folder_with(
    from: &Path,
    to: &Path,
    skip: &[PathBuf],
    may_replace: impl Fn(&Path) -> bool,
    build: bool,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Stage),
) -> io::Result<Vec<String>> {
    let _low = crate::process::background();
    let records = from.join("steamapps");
    let mut left_out = skip.to_vec();
    left_out.push(records.clone());
    let (mut plan, mut records_plan) = (Plan::default(), Plan::default());
    plan_folder(from, to, &left_out, false, cancel, &mut plan)?;
    plan.jobs.sort_by_key(|job| std::cmp::Reverse(job.size));
    let swap = swap_folder(to);
    if std::fs::symlink_metadata(&records).is_ok_and(|meta| crate::paths::is_reparse(&meta)) {
        plan.links.push(records);
    } else if records.is_dir() {
        plan_folder(&records, &swap.join("new"), &[], false, cancel, &mut records_plan)?;
    }
    if let Some(link) = plan.links.iter().chain(&records_plan.links).next() {
        return Err(io::Error::other(format!("{} is a junction or link to another folder, which a copy doesn't follow. Move what it leads to out of the install, or remove it, first", link.display())));
    }
    let (mut files, steam) = (plan.jobs, records_plan.jobs);
    check_room(to, space_needed(&files).saturating_add(space_needed(&steam)))?;
    if let Some(job) = files.iter().chain(&steam).find(|job| !may_replace(&job.to) && job.to.is_file()) {
        return Err(io::Error::other(format!(
            "{} would have been replaced without a backup, so nothing was copied",
            job.to.display()
        )));
    }
    let total: u64 = files.iter().chain(&steam).map(|job| job.size).sum();
    let mut report = |done: u64| {
        let percent = if total == 0 { 100.0 } else { done as f32 / total as f32 * 100.0 };
        progress(Stage {
            phase: "Copying files",
            percent: Some(percent),
            done,
            total,
        });
    };
    let marked = CopyMark::begin(to, build && !(files.is_empty() && steam.is_empty()))?;
    let lists = if build { take_build_lists(&mut files, to) } else { Vec::new() };
    report(0);
    let mut done = 0;
    let (mut failed, mut copied) = copy_jobs_counted(&files, cancel, &mut done, &mut report);
    if build && failed.is_empty() && !cancel.load(Ordering::Relaxed) {
        remove_dropped(from, to);
        let (lists_failed, lists_copied) = copy_jobs_counted(&lists, cancel, &mut done, &mut report);
        failed.extend(lists_failed);
        copied += lists_copied;
    }
    if cancel.load(Ordering::Relaxed) {
        marked.end(copied);
        return Err(io::Error::other("cancelled"));
    }
    failed.extend(plan.empty.iter().filter_map(|folder| {
        std::fs::create_dir_all(folder)
            .err()
            .map(|error| format!("{}: {error}", folder.display()))
    }));
    log_failures(&failed);
    if !failed.is_empty() || steam.is_empty() {
        marked.end(copied);
        return Ok(failed);
    }
    let failed = switch_records(&steam, to, &swap, cancel, &mut done, &mut report)?;
    log_failures(&failed);
    Ok(failed)
}

/// Says how many files couldn't be copied, and what went wrong with the first.
pub fn not_copied(failed: &[String]) -> String {
    format!(
        "{} files could not be copied, {}",
        failed.len(),
        failed.first().map_or("", String::as_str)
    )
}

/// Keeps the first few files that couldn't be copied in the app log, with why.
fn log_failures(failed: &[String]) {
    const SHOWN: usize = 5;
    for line in failed.iter().take(SHOWN) {
        crate::engine::write_app_log("app", &format!("Couldn't copy {line}"));
    }
    if failed.len() > SHOWN {
        crate::engine::write_app_log("app", &format!("Couldn't copy {} more files", failed.len() - SHOWN));
    }
}

/// Refuses a copy that wouldn't fit, or the drive would fill and every file after that would fail.
fn check_room(folder: &Path, needed: u64) -> io::Result<()> {
    match crate::process::disk_free(folder).filter(|free| *free < needed) {
        None => Ok(()),
        Some(free) => {
            let gb = |bytes: u64| bytes as f64 / 1e9;
            Err(io::Error::other(format!(
                "there isn't enough free space: it needs {:.1} GB and {:.1} GB is free",
                gb(needed),
                gb(free)
            )))
        }
    }
}

/// A swap folder's name: this, then a random 16-digit hex id, so it can't be a folder of anyone else's.
const SWAP_PREFIX: &str = "steamapps.hub-swap-";

/// A new folder to swap Steam's records through. The new set goes in its `new`, the old one in its `old`.
fn swap_folder(folder: &Path) -> PathBuf {
    folder.join(format!("{SWAP_PREFIX}{}", crate::config::new_id()))
}

/// The swap folders earlier copies left in `folder`, as when the app closed mid-swap.
fn swap_folders(folder: &Path) -> Vec<PathBuf> {
    let ours = |name: &str| {
        name.strip_prefix(SWAP_PREFIX)
            .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(ours) && entry.path().is_dir())
        .map(|entry| entry.path())
        .collect()
}

/// The records a swap cut off between its two renames would have put in place. Its `old` is only
/// there once the new set is complete, so the new set is then the one to use.
fn cut_off_records(folder: &Path) -> Option<PathBuf> {
    if folder.join("steamapps").exists() {
        return None;
    }
    swap_folders(folder)
        .into_iter()
        .filter(|swap| swap.join("old").is_dir())
        .find_map(|swap| ["new", "old"].map(|set| swap.join(set)).into_iter().find(|set| set.is_dir()))
}

/// Puts back the records of a swap that was cut off between its renames, then clears away the
/// swap folders earlier copies left.
fn recover_records(folder: &Path) -> io::Result<()> {
    if let Some(records) = cut_off_records(folder) {
        std::fs::rename(records, folder.join("steamapps"))?;
    }
    for swap in swap_folders(folder) {
        std::fs::remove_dir_all(swap)?;
    }
    Ok(())
}

/// Copies the new Steam records (already planned into `swap`'s `new`) beside the old ones, then
/// swaps them in, so a failed or cancelled copy leaves the old set whole and a finished one only the
/// new set. The old folder goes with the swap, and Steam's half-finished downloads in it too. A
/// swap cut off between its renames is still read through `read_manifest`, and put right here.
fn switch_records(
    steam: &[CopyJob],
    folder: &Path,
    swap: &Path,
    cancel: &AtomicBool,
    done: &mut u64,
    report: &mut impl FnMut(u64),
) -> io::Result<Vec<String>> {
    recover_records(folder)?;
    // Made here, under a new name, so nothing this app didn't make is ever moved or removed.
    std::fs::create_dir(swap)?;
    let (failed, _) = copy_jobs_counted(steam, cancel, done, report);
    if cancel.load(Ordering::Relaxed) || !failed.is_empty() {
        let _ = std::fs::remove_dir_all(swap);
        return if !failed.is_empty() && !cancel.load(Ordering::Relaxed) {
            Ok(failed)
        } else {
            Err(io::Error::other("cancelled"))
        };
    }
    let (live, new, old) = (folder.join("steamapps"), swap.join("new"), swap.join("old"));
    if live.exists() {
        std::fs::rename(&live, &old).inspect_err(|_| drop(std::fs::remove_dir_all(swap)))?;
    }
    if let Err(error) = std::fs::rename(&new, &live) {
        let _ = std::fs::rename(&old, &live);
        if live.exists() {
            let _ = std::fs::remove_dir_all(swap);
        }
        return Err(error);
    }
    let _ = std::fs::remove_dir_all(swap);
    Ok(Vec::new())
}

/// Preserve the existing backup and copy path for unowned data files. A generic
/// copy must never replace a managed subtree or introduce an executable plugin.
pub(crate) fn managed_copy_target(path: &Path, regular: bool) -> io::Result<bool> {
    if !path.is_absolute() {
        return Ok(false);
    }
    let dir = |p: &Path, name: &str| p.file_name().is_some_and(|v| v.eq_ignore_ascii_case(name));
    if !regular {
        let bin = path
            .parent()
            .filter(|p| dir(p, "Plugins"))
            .and_then(Path::parent)
            .filter(|p| dir(p, "ArkApi"))
            .and_then(Path::parent)
            .filter(|p| dir(p, "Win64"));
        if let Some(bin) = bin.filter(|p| p.is_dir()) {
            let managed = crate::plugins::managed_names(bin).map_err(io::Error::other)?;
            return Ok(managed.iter().any(|name| dir(path, name)));
        }
    }
    if regular
        && path
            .extension()
            .is_some_and(|v| ["dll", "exe", "pdb", "arkapi", "asi"].iter().any(|ext| v.eq_ignore_ascii_case(ext)))
    {
        return Ok(path
            .ancestors()
            .any(|p| dir(p, "Plugins") && p.parent().is_some_and(|a| dir(a, "ArkApi"))));
    }
    Ok(false)
}

/// A save can use any name directly below Saved. When save exclusion is active,
/// keep unknown subtrees out, even for folders created during backup. Loose
/// notes, third-party settings and other ordinary files can still come along.
pub(crate) fn excluded_from_copy(path: &Path, regular: bool, skip: &[PathBuf]) -> bool {
    // Core packages are extracted under a staging directory and use reserved_api_path.
    // Generic game copies must never transfer plugin trust, journals or active DLLs.
    if let (Some(name), Some(parent)) = (path.file_name(), path.parent()) {
        let below = |p: &Path, s: &str| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(s));
        if below(parent, "Win64") && name.to_string_lossy().to_ascii_lowercase().starts_with(".hub-") {
            return true;
        }
    }
    skip.iter().any(|entry| {
        path.as_os_str().eq_ignore_ascii_case(entry)
            || (entry.file_name().is_some_and(|n| n.eq_ignore_ascii_case("SavedArks"))
                && entry
                    .parent()
                    .zip(path.parent())
                    .is_some_and(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b))
                && if regular {
                    path.extension()
                        .is_some_and(|ext| ext.to_string_lossy().to_ascii_lowercase().starts_with("ark") || ext.eq_ignore_ascii_case("sav"))
                } else {
                    !path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Config"))
                })
    })
}

/// The folders holding a server's world and mod data, for leaving out of a copy.
pub fn save_folders(install: &Path) -> Vec<PathBuf> {
    let saved = install.join("ShooterGame").join("Saved");
    vec![saved.join("SavedArks"), saved.join("SaveGames")]
}

/// Copies files on several threads. Returns each that failed, with why, and how many were copied,
/// which an empty file counts in too.
fn copy_jobs_counted(jobs: &[CopyJob], cancel: &AtomicBool, done: &mut u64, report: &mut impl FnMut(u64)) -> (Vec<String>, usize) {
    let (mut failed, mut copied_files) = (Vec::new(), 0);
    if jobs.is_empty() || cancel.load(Ordering::Relaxed) {
        return (failed, copied_files);
    }
    let next = AtomicUsize::new(0);
    let (sender, finished) = mpsc::sync_channel(COPY_THREADS * 4);
    std::thread::scope(|scope| {
        for _ in 0..COPY_THREADS.min(jobs.len()) {
            let (sender, next) = (sender.clone(), &next);
            scope.spawn(move || {
                let mut ready = std::collections::HashSet::new();
                while !cancel.load(Ordering::Relaxed) {
                    let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    let copied = (|| {
                        if let Some(parent) = job.to.parent().filter(|parent| !ready.contains(parent)) {
                            std::fs::create_dir_all(parent)?;
                            ready.insert(parent);
                        }
                        copy_file(job)
                    })();
                    if sender.send((job, copied)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        for (job, copied) in finished {
            match copied {
                // Only what was copied counts as done, so a caller can tell when the target changed.
                Ok(()) => {
                    *done += job.size;
                    copied_files += 1;
                }
                Err(error) => failed.push(format!("{} to {}: {error}", job.from.display(), job.to.display())),
            }
            report(*done);
        }
    });
    (failed, copied_files)
}

/// The room a copy needs: what files grow by, plus old files staying until each new one is finished.
/// The largest files may be new. Count the largest simultaneous replacements anywhere in the queue.
fn space_needed(jobs: &[CopyJob]) -> u64 {
    let mut growth = 0u64;
    let mut retained = [0; COPY_THREADS];
    for job in jobs {
        growth = growth.saturating_add(job.size.saturating_sub(job.previous));
        let extra = job.previous.min(job.size);
        if extra > retained[0] {
            retained[0] = extra;
            retained.sort_unstable();
        }
    }
    retained.into_iter().fold(growth, u64::saturating_add)
}

/// Copies the shared download into a server, leaving its saved data alone. Returns how many
/// files could not be copied. Steam's records only change once every game file is in place, so
/// a cancelled or failed copy never makes a server claim a build it doesn't have.
pub fn copy_update(cache: &Path, folder: &Path, smart: bool, cancel: &AtomicBool, mut progress: impl FnMut(Stage)) -> io::Result<usize> {
    let _low = crate::process::background();
    let swap = swap_folder(folder);
    let (plan, records_plan) = plan_copy(cache, folder, &swap.join("new"), smart, cancel)?;
    // A junction in the download is never followed. It counts as a file that couldn't be copied, so Steam checks the server.
    let links: Vec<String> = plan
        .links
        .iter()
        .chain(&records_plan.links)
        .map(|link| format!("{}: it is a junction or link to another folder", link.display()))
        .collect();
    let (mut game, steam) = (plan.jobs, records_plan.jobs);
    // Checked first, or every file would fail and Steam would be asked for the whole game instead.
    check_room(folder, space_needed(&game).saturating_add(space_needed(&steam)))?;
    let lists = take_build_lists(&mut game, folder);
    let total: u64 = game.iter().chain(&lists).chain(&steam).map(|job| job.size).sum();
    let mut report = |done: u64| {
        let percent = if total == 0 { 100.0 } else { done as f32 / total as f32 * 100.0 };
        progress(Stage {
            phase: "Copying files",
            percent: Some(percent),
            done,
            total,
        });
    };
    // Before the first file is replaced. Once one is, only the caller clears it, when the whole build is in place.
    let marked = CopyMark::begin(folder, !game.is_empty() || !lists.is_empty() || !steam.is_empty())?;
    report(0);
    let mut done = 0;
    let (mut failed, mut copied) = copy_jobs_counted(&game, cancel, &mut done, &mut report);
    failed.extend(links);
    if failed.is_empty() && !cancel.load(Ordering::Relaxed) {
        remove_dropped(cache, folder);
        let (lists_failed, lists_copied) = copy_jobs_counted(&lists, cancel, &mut done, &mut report);
        failed.extend(lists_failed);
        copied += lists_copied;
    }
    if cancel.load(Ordering::Relaxed) {
        marked.end(copied);
        return Err(io::Error::other("cancelled"));
    }
    log_failures(&failed);
    if !failed.is_empty() || steam.is_empty() {
        marked.end(copied);
        return Ok(failed.len());
    }
    let failed = switch_records(&steam, folder, &swap, cancel, &mut done, &mut report)?;
    log_failures(&failed);
    Ok(failed.len())
}

/// Takes the game's own lists out of a build's copy: the old build's stay until what they name and the new
/// build doesn't have is taken out, so a copy cut off before that can still tell.
fn take_build_lists(jobs: &mut Vec<CopyJob>, folder: &Path) -> Vec<CopyJob> {
    jobs.extract_if(.., |job| {
        job.to.parent() == Some(folder)
            && BUILD_LISTS
                .iter()
                .any(|name| job.to.file_name().is_some_and(|file| file.eq_ignore_ascii_case(name)))
    })
    .collect()
}

/// The game's own lists of the files a build is made of, one `path<tab>date` to a line. On the live
/// build they hold every .pak and the loose files, but not a .pak's .ucas and .utoc.
const BUILD_LISTS: [&str; 2] = ["Manifest_NonUFSFiles_Win64.txt", "Manifest_UFSFiles_Win64.txt"];
/// Over twice the 26 MB of the live build's longest list.
const LIST_MOST: u64 = 64 << 20;
/// Far over the 160 files of the live build.
const GAME_FILES_MOST: usize = 20_000;
pub(crate) const SERVER_PROGRAM: &str = "ShooterGame/Binaries/Win64/ArkAscendedServer.exe";

/// The files the server's build has that the one in `cache` dropped: named in the server's lists, not in
/// the new ones, and not in `cache`. Only plain files inside the install, never its saved data. Empty
/// unless all of the lists can be read.
fn dropped_files(cache: &Path, folder: &Path) -> Vec<PathBuf> {
    use std::path::Component;
    let read = |root: &Path| BUILD_LISTS.map(|name| read_list(&root.join(name)));
    let ([Some(old_loose), Some(old_packed)], [Some(new_loose), Some(new_packed)]) = (read(folder), read(cache)) else {
        return Vec::new();
    };
    let names = |text: &'_ str| {
        text.lines()
            .filter_map(|line| line.split('\t').next())
            .map(|name| name.trim().replace('\\', "/"))
            .filter(|name| !name.is_empty())
            .map(|name| {
                let lower = name.to_lowercase();
                (name, lower)
            })
            .collect::<Vec<(String, String)>>()
    };
    let kept: std::collections::HashSet<String> = [new_loose, new_packed]
        .iter()
        .flat_map(|text| names(text).into_iter().map(|(_, lower)| lower))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let dropped = [old_loose, old_packed]
        .iter()
        .flat_map(|text| names(text))
        .filter(|(_, lower)| !kept.contains(lower) && seen.insert(lower.clone()))
        .collect::<Vec<_>>();
    let Ok(root) = folder.canonicalize() else {
        return Vec::new();
    };
    // Saved is the server's own, and where the game's programs are, the Server API and plugins put files too.
    let mut kept_out = Vec::new();
    for part in ["Saved", "Binaries"] {
        match root.join("ShooterGame").join(part).canonicalize() {
            Ok(place) => kept_out.push(place),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Vec::new(),
        }
    }
    // Windows takes `Saved.` for `Saved`, and a link can lead there too. So the file found has to be the one the list
    // names, letter for letter but for case. Any other is left.
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    let named = |path: &Path| {
        path.components().all(|part| matches!(part, Component::Normal(_)))
            && folder.join(path).canonicalize().is_ok_and(|found| {
                lower(&found) == lower(&root.join(path.components().collect::<PathBuf>()))
                    && !kept_out.iter().any(|place| found.starts_with(place))
            })
    };
    let with_companions = |path: PathBuf| {
        let pack = path.extension().is_some_and(|kind| kind.eq_ignore_ascii_case("pak"));
        let companions = if pack {
            vec![path.with_extension("ucas"), path.with_extension("utoc")]
        } else {
            Vec::new()
        };
        companions.into_iter().chain([path])
    };
    dropped
        .into_iter()
        .flat_map(|(name, _)| with_companions(PathBuf::from(name)))
        .filter(|path| matches!(cache.join(path).try_exists(), Ok(false)))
        .filter(|path| named(path))
        .map(|path| folder.join(path))
        .filter(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
        .collect()
}

/// Takes out what the build being put in place doesn't have, as the game would still load a .pak left behind. One that
/// can't go is said in the app log and left.
fn remove_dropped(cache: &Path, folder: &Path) {
    for path in dropped_files(cache, folder) {
        crate::engine::write_app_log(
            "app",
            &match std::fs::remove_file(&path) {
                Ok(()) => format!("Removed {}, which this build doesn't have", path.display()),
                Err(error) => format!("This build doesn't have {}, but it couldn't be removed: {error}", path.display()),
            },
        );
    }
}

const DEPOT_ID: u32 = 2_430_931;
/// Where manifest ids of older builds are listed.
pub const MANIFEST_LIST_URL: &str = "https://steamdb.info/depot/2430931/manifests/";

/// Manifest ids are plain numbers. Anything else is refused before it reaches SteamCMD.
pub fn valid_manifest(text: &str) -> bool {
    (1..=20).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

fn depot_arguments(manifest: &str) -> Vec<String> {
    steam_arguments(
        [
            "+login",
            "anonymous",
            "+download_depot",
            &APP_ID.to_string(),
            &DEPOT_ID.to_string(),
            manifest,
            "+quit",
        ]
        .map(String::from),
    )
}

/// SteamCMD keeps depot downloads in its own folder, not in the server's.
fn depot_folder(steamcmd: &Path) -> PathBuf {
    steamcmd
        .parent()
        .unwrap_or(Path::new("."))
        .join("steamapps")
        .join("content")
        .join(format!("app_{APP_ID}"))
        .join(format!("depot_{DEPOT_ID}"))
}

/// Puts the manifest id in Steam's record of the depot. Only the
/// depot's own block is touched; without one the record is left as it is.
fn with_manifest(text: &str, manifest: &str) -> String {
    let (mut in_depot, mut done) = (false, false);
    text.split_inclusive('\n')
        .map(|line| {
            if done {
                return line.to_string();
            }
            let tidy = line.trim();
            if tidy == format!("\"{DEPOT_ID}\"") {
                in_depot = true;
            } else if tidy == "}" {
                in_depot = false;
            } else if in_depot && tidy.starts_with("\"manifest\"") {
                let mut parts: Vec<&str> = line.split('"').collect();
                if parts.len() > 3 {
                    parts[3] = manifest;
                    done = true;
                    return parts.join("\"");
                }
            }
            line.to_string()
        })
        .collect()
}

/// Left in the depot folder by a rollback, so a later one may clear what a crash left behind there,
/// but never a folder someone else put there, such as a server installed in place from it.
const STAGING_MARK: &str = ".ark-server-hub-rollback";

/// Checks the depot folder may be cleared now, saying in `log` which folders couldn't be checked. It
/// must be in SteamCMD's folder on disk, not led out by a junction, and hold none of the folders in
/// `protected`, which are every server's install, backups and cluster data and the shared download.
/// One of those that can't be checked on disk counts only if the nearest folder of it that can
/// overlaps the depot folder. And it must be this app's own, marked by an earlier rollback, or empty.
fn check_staging_location(home: &Path, content: &Path, protected: &[PathBuf], log: &mut impl FnMut(String)) -> Result<(), String> {
    crate::paths::ensure_inside(content, home).map_err(|error| format!("SteamCMD's download folder can't be used ({error})"))?;
    let real = crate::paths::Real::of(content).map_err(|error| format!("SteamCMD's download folder can't be checked ({error})"))?;
    for path in protected.iter().filter(|path| !path.as_os_str().is_empty()) {
        match crate::paths::compare(path, &real, |path, content| path.within(content) || content.within(path)) {
            Ok(false) => {}
            Ok(true) => {
                return Err(format!(
                    "SteamCMD's download folder, {}, holds {}, which a server uses. Move that server's files first",
                    content.display(),
                    path.display()
                ))
            }
            Err(error) => log(format!(
                "{} couldn't be checked ({error}), so it was left out of the check of SteamCMD's download folder",
                path.display()
            )),
        }
    }
    Ok(())
}

fn staging_problem(home: &Path, content: &Path, protected: &[PathBuf], log: &mut impl FnMut(String)) -> Result<(), String> {
    check_staging_location(home, content, protected, log)?;
    let empty = std::fs::read_dir(content).is_ok_and(|mut entries| entries.next().is_none());
    if std::fs::symlink_metadata(content).is_ok() && !empty && !content.join(STAGING_MARK).is_file() {
        return Err(format!(
            "SteamCMD's download folder, {}, holds files this app didn't put there. Move or delete them first",
            content.display()
        ));
    }
    Ok(())
}

/// Downloads one older build of the server's depot with SteamCMD and copies it over the server,
/// leaving saved data alone. SteamCMD always downloads to the same folder, which is cleared before
/// and after, so each time it's refused when that would take files `protected` gives, read afresh as
/// servers can change meanwhile, or files it didn't put there.
#[allow(clippy::too_many_arguments)]
pub fn rollback(
    steamcmd: &Path,
    folder: &Path,
    protected: impl Fn() -> Vec<PathBuf>,
    manifest: &str,
    retries: u32,
    cancel: &AtomicBool,
    mut log: impl FnMut(String),
    mut progress: impl FnMut(Stage),
) -> io::Result<()> {
    if !valid_manifest(manifest) {
        return Err(io::Error::other("the manifest id must be a number"));
    }
    let content = depot_folder(steamcmd);
    let home = steamcmd.parent().unwrap_or(Path::new("."));
    let _turn = steamcmd_turn(steamcmd, cancel, &mut log)?;
    #[cfg(target_os = "linux")]
    let locked = conpty::SteamcmdLock::acquire(home)?;
    let guarded = || protected().into_iter().chain([folder.to_path_buf()]).collect::<Vec<_>>();
    staging_problem(home, &content, &guarded(), &mut log).map_err(io::Error::other)?;
    #[cfg(target_os = "linux")]
    let mut reports = Vec::new();
    let result = download_and_copy(
        steamcmd,
        #[cfg(target_os = "linux")]
        (&locked, &mut reports),
        &content,
        folder,
        &guarded,
        manifest,
        retries,
        cancel,
        &mut log,
        &mut progress,
    );
    // A part or whole download is several GB, and is never reused. Checked again, as it took a while.
    #[cfg(target_os = "linux")]
    for depot in reports {
        let cleanup = reported_depot(home, &content, &depot.path, &guarded(), &mut log).and_then(|current| {
            if current != depot {
                return Err(io::Error::other("the download folder was replaced"));
            }
            remove_staging(&depot.path)
        });
        match cleanup {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                log(format!("Couldn't remove SteamCMD's download at {}: {error}", depot.path.display()));
            }
            _ => {}
        }
    }
    finish_rollback(result, home, &content, &guarded(), &mut log)
}

fn finish_rollback(
    result: io::Result<()>,
    home: &Path,
    content: &Path,
    protected: &[PathBuf],
    log: &mut impl FnMut(String),
) -> io::Result<()> {
    let cleanup = staging_problem(home, content, protected, log)
        .map_err(io::Error::other)
        .and_then(|()| remove_staging(content));
    if let Err(error) = &cleanup {
        log(format!("The download was left in place, as {error}"));
    }
    result
}

fn remove_staging(content: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(content) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq)]
struct ReportedDepot {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(target_os = "linux")]
fn reported_depot(
    home: &Path,
    staging: &Path,
    report: &Path,
    protected: &[PathBuf],
    log: &mut impl FnMut(String),
) -> io::Result<ReportedDepot> {
    use std::os::unix::fs::MetadataExt;
    let root = staging.parent().unwrap().canonicalize()?;
    check_staging_location(home, &root, &[], log).map_err(io::Error::other)?;
    let invalid = || io::Error::other(format!("SteamCMD reported an unsafe depot path: {}", report.display()));
    if !report.is_absolute() || std::fs::symlink_metadata(report)?.is_symlink() {
        return Err(invalid());
    }
    let actual = report.canonicalize()?;
    let metadata = actual.metadata()?;
    // SAFETY: geteuid takes no arguments and returns the user running SteamCMD.
    let owner = unsafe { libc::geteuid() };
    if actual == root || !actual.starts_with(&root) || !metadata.is_dir() || metadata.uid() != owner {
        return Err(invalid());
    }
    check_staging_location(home, &actual, protected, log).map_err(io::Error::other)?;
    Ok(ReportedDepot {
        path: actual,
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

/// Snapshot names before SteamCMD can write them. Even a pre-existing file might be replaced by a directory.
#[cfg(target_os = "linux")]
fn existing_depot_paths(staging: &Path) -> io::Result<std::collections::HashSet<PathBuf>> {
    let staging = staging.canonicalize()?;
    let mut pending = vec![staging.parent().unwrap().to_path_buf()];
    let mut existing = std::collections::HashSet::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if path != staging && entry.file_type()?.is_dir() {
                pending.push(path.clone());
            }
            existing.insert(path);
        }
    }
    Ok(existing)
}

/// Clears the depot folder for a new attempt, once it's checked again, and marks it as this app's.
fn fresh_staging(home: &Path, content: &Path, protected: &[PathBuf], log: &mut impl FnMut(String)) -> io::Result<()> {
    staging_problem(home, content, protected, log).map_err(io::Error::other)?;
    remove_staging(content)?;
    std::fs::create_dir_all(content)?;
    std::fs::write(content.join(STAGING_MARK), b"")
}

/// True when a SteamCMD line says the depot didn't come down, whatever its exit code says.
fn depot_failed(line: &str) -> bool {
    let lower = line.to_lowercase();
    lower.contains("error!") || lower.contains("depot download failed") || lower.contains("failed to download")
}

#[cfg(target_os = "linux")]
fn depot_download_path(line: &str) -> Option<&Path> {
    let path = line
        .trim_start()
        .strip_prefix("Depot download complete")?
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    Some(Path::new(path.strip_prefix('"')?.split_once('"')?.0))
}

#[derive(Default)]
struct DepotOutcome {
    complete: bool,
    problem: Option<String>,
}

impl DepotOutcome {
    fn line(&mut self, line: &str) {
        self.complete |= line.trim_start().starts_with("Depot download complete");
        if depot_failed(line) {
            self.problem = Some(line.to_string());
        }
    }

    /// As for an update, what SteamCMD printed decides: it can end with a failing code after a download that worked.
    fn ready(&self, content: &Path, cancel: &AtomicBool) -> bool {
        self.complete && self.problem.is_none() && !cancel.load(Ordering::Relaxed) && content.join("ShooterGame").is_dir()
    }
}

#[allow(clippy::too_many_arguments)]
fn download_and_copy(
    steamcmd: &Path,
    #[cfg(target_os = "linux")] (locked, reports): (&conpty::SteamcmdLock, &mut Vec<ReportedDepot>),
    content: &Path,
    folder: &Path,
    protected: &impl Fn() -> Vec<PathBuf>,
    manifest: &str,
    retries: u32,
    cancel: &AtomicBool,
    log: &mut impl FnMut(String),
    progress: &mut impl FnMut(Stage),
) -> io::Result<()> {
    let home = steamcmd.parent().unwrap_or(Path::new("."));
    let (mut problem, mut stuck_runs) = (String::new(), 0);
    let mut good = false;
    #[cfg(target_os = "linux")]
    let mut downloaded = PathBuf::new();
    #[cfg(target_os = "linux")]
    let mut existing = std::collections::HashSet::new();
    let attempts = retries.max(1);
    for attempt in 1..=attempts {
        fresh_staging(home, content, &protected(), log)?;
        #[cfg(target_os = "linux")]
        if attempt == 1 {
            existing = existing_depot_paths(content)?;
        }
        let mut outcome = DepotOutcome::default();
        #[cfg(target_os = "linux")]
        let (mut reported, mut disk_space, content_log) = (Vec::new(), None, ContentLog::before(steamcmd));
        let stuck = run_steamcmd(
            steamcmd,
            #[cfg(target_os = "linux")]
            locked,
            &depot_arguments(manifest),
            cancel,
            &DEPOT_PATIENCE,
            &mut || {},
            log,
            |line| {
                outcome.line(line);
                #[cfg(target_os = "linux")]
                {
                    if let Some(path) = depot_download_path(line) {
                        reported.push(path.to_owned());
                    }
                    if disk_space_failure(line) {
                        disk_space = Some(line.to_owned());
                    }
                }
                if let Some(stage) = stage_in(line) {
                    progress(stage);
                }
                outcome.complete || outcome.problem.is_some()
            },
        );
        #[cfg(target_os = "linux")]
        let candidate = {
            let default = content.parent().unwrap().canonicalize()?.join(content.file_name().unwrap());
            let mut last = None;
            for report in reported {
                last = Some(reported_depot(home, content, &report, &protected(), log).and_then(|depot| {
                    if depot.path == default {
                        return Ok(depot.path);
                    }
                    if existing.contains(&depot.path)
                        && !std::fs::symlink_metadata(depot.path.join(STAGING_MARK)).is_ok_and(|meta| meta.is_file())
                    {
                        let message = format!(
                            "SteamCMD's reported depot, {}, was left in place because it already existed without this app's staging mark",
                            depot.path.display()
                        );
                        log(message.clone());
                        return Err(io::Error::other(message));
                    }
                    let path = depot.path.clone();
                    if !reports.contains(&depot) {
                        reports.push(depot);
                    }
                    Ok(path)
                }));
            }
            last.transpose()?
        };
        let stuck = stuck?;
        #[cfg(target_os = "linux")]
        let successful_path = if outcome.complete && outcome.problem.is_none() && !cancel.load(Ordering::Relaxed) {
            candidate
                .as_deref()
                .ok_or_else(|| io::Error::other("SteamCMD did not report the depot download path"))?
        } else {
            content
        };
        #[cfg(not(target_os = "linux"))]
        let successful_path = content;
        // The game's files sit under ShooterGame, so an empty or missing folder isn't a download.
        if outcome.ready(successful_path, cancel) {
            #[cfg(target_os = "linux")]
            {
                downloaded = successful_path.to_path_buf();
            }
            good = true;
            break;
        }
        stuck_runs += u32::from(stuck.is_some());
        let last_try = attempt == attempts || give_up(stuck.as_ref(), stuck_runs);
        problem = outcome.problem.or(stuck.map(|stuck| stuck.why)).unwrap_or_default();
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        #[cfg(target_os = "linux")]
        if let Some(line) = disk_space.or_else(|| content_log.disk_space_failure()) {
            return Err(steam_disk_full(&line));
        }
        log(format!("SteamCMD attempt {attempt} of {attempts} failed"));
        if last_try {
            break;
        }
        wait_between(attempt, &DEPOT_PATIENCE, cancel)?;
    }
    #[cfg(target_os = "linux")]
    let content = downloaded.as_path();
    if !good {
        return Err(io::Error::other(if problem.is_empty() {
            "SteamCMD could not download that manifest".to_string()
        } else {
            problem
        }));
    }
    // Skips go by the download's own paths. Saved holds the worlds and the settings files.
    let skip = [content.join("ShooterGame").join("Saved"), content.join(STAGING_MARK)];
    // The install is marked before its first file is replaced; once one is, only the caller clears it.
    let failed = copy_folder_with(content, folder, &skip, |_| true, true, cancel, progress)?;
    if !failed.is_empty() {
        return Err(io::Error::other(not_copied(&failed)));
    }
    let record = folder.join("steamapps").join(format!("appmanifest_{APP_ID}.acf"));
    if let Ok(text) = std::fs::read_to_string(&record) {
        crate::config::atomic_write(&record, with_manifest(&text, manifest).as_bytes())?;
    }
    Ok(())
}

/// Left in an install from just before an update or rollback first replaces one of its files until the
/// whole build is verified in place, so a half-replaced install, which may hold two builds, is never
/// started, even after this app was closed or crashed meanwhile.
const REPAIR_MARK: &str = "hub-repair-needed.txt";

/// Marks the install as being replaced. Written to disk before anything in it changes.
pub fn mark_repair(folder: &Path) -> io::Result<()> {
    std::fs::create_dir_all(folder)?;
    crate::config::atomic_write(&folder.join(REPAIR_MARK), b"Ark Server Hub was replacing this server's files and didn't finish. Update the server or check its files to repair it before starting.\r\n")
}

/// True while the install was left part replaced.
pub fn needs_repair(folder: &Path) -> bool {
    !folder.as_os_str().is_empty()
        && !matches!(std::fs::symlink_metadata(folder.join(REPAIR_MARK)), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// Ends the mark once the whole build is in place.
pub fn clear_repair(folder: &Path) -> io::Result<()> {
    match std::fs::remove_file(folder.join(REPAIR_MARK)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Installed build id, read from the Steam manifest.
pub fn installed_build(folder: &Path) -> Option<String> {
    manifest_value(&read_manifest(folder)?, "buildid")
}

pub(crate) fn installed_build_and_branch(folder: &Path) -> Option<(String, String)> {
    let text = read_manifest(folder)?;
    Some((manifest_value(&text, "buildid")?, manifest_branch(&text).to_owned()))
}

pub(crate) fn installed_branch(folder: &Path) -> String {
    read_manifest(folder).map_or_else(|| PUBLIC_BRANCH.into(), |text| manifest_branch(&text).into())
}

pub(crate) fn branch_is_public(branch: &str) -> bool {
    branch.eq_ignore_ascii_case(PUBLIC_BRANCH)
}

fn config_branch<'a>(text: &'a str, config: &str) -> Option<&'a str> {
    let section = vdf_at(text, &["AppState", config])?;
    Some(vdf_at(section, &["BetaKey"]).filter(|key| !key.is_empty()).unwrap_or(PUBLIC_BRANCH))
}

fn manifest_branch(text: &str) -> &str {
    config_branch(text, "MountedConfig")
        .or_else(|| config_branch(text, "UserConfig"))
        .unwrap_or(PUBLIC_BRANCH)
}

pub(crate) fn update_branch(folder: &Path, selection: BranchUpdate) -> io::Result<(String, Option<String>)> {
    let text = read_manifest_result(folder)?;
    update_branch_args(text.as_deref().unwrap_or_default(), selection)
}

fn update_branch_args(text: &str, selection: BranchUpdate) -> io::Result<(String, Option<String>)> {
    if selection == BranchUpdate::SwitchToPublic {
        return Ok((PUBLIC_BRANCH.into(), Some(PUBLIC_BRANCH.into())));
    }
    let branch = manifest_branch(text);
    if config_branch(text, "UserConfig").is_some_and(|choice| !choice.eq_ignore_ascii_case(branch)) {
        return Err(io::Error::other(
            "Steam's selected and installed branches differ. Finish the branch change in SteamCMD or explicitly switch to stable.",
        ));
    }
    if !branch.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
        || !branch.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
    {
        return Err(io::Error::other(format!("Steam branch name {branch:?} is unsupported.")));
    }
    let beta = (!branch_is_public(branch)).then(|| branch.to_owned());
    Ok((branch.to_ascii_lowercase(), beta))
}

#[derive(Debug)]
pub(crate) struct StaleSteamBuild {
    pub branch: String,
    pub build: String,
    installed: String,
}

impl std::fmt::Display for StaleSteamBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SteamCMD said the server was already up to date, but branch {} requires build {} and build {} is installed.",
            self.branch, self.build, self.installed
        )
    }
}

impl std::error::Error for StaleSteamBuild {}

fn verify_update(text: &str, release: &BranchRelease, completion: UpdateCompletion) -> io::Result<()> {
    let branch = release.branch.as_str();
    let installed = vdf_at(text, &["AppState", "buildid"]).unwrap_or("unknown");
    if installed != release.build {
        if matches!(completion, UpdateCompletion::AlreadyCurrent) {
            return Err(io::Error::other(StaleSteamBuild {
                branch: branch.into(),
                build: release.build.clone(),
                installed: installed.into(),
            }));
        }
        return Err(io::Error::other(format!(
            "Steam branch {branch} requires build {}, but the installed build is {installed}.",
            release.build
        )));
    }
    if !manifest_branch(text).eq_ignore_ascii_case(branch)
        || config_branch(text, "UserConfig").is_some_and(|choice| !choice.eq_ignore_ascii_case(branch))
    {
        return Err(io::Error::other(format!("Steam did not install the requested branch {branch}.")));
    }
    let depot = vdf_at(text, &["AppState", "InstalledDepots", &DEPOT_ID.to_string(), "manifest"]);
    if depot != Some(release.depot.as_str()) {
        return Err(io::Error::other(format!(
            "The installed server depot does not match branch {branch} and build {installed}."
        )));
    }
    if vdf_at(text, &["AppState", "StateFlags"]) != Some(FULLY_INSTALLED) {
        return Err(io::Error::other("Steam did not finish installing the server."));
    }
    Ok(())
}

/// Identity to remember for an install that has just been verified.
pub(crate) fn installed_release(folder: &Path) -> Option<BranchRelease> {
    let text = read_manifest(folder)?;
    Some(BranchRelease {
        branch: manifest_branch(&text).to_owned(),
        build: digits(vdf_at(&text, &["AppState", "buildid"]))?,
        depot: digits(vdf_at(&text, &["AppState", "InstalledDepots", &DEPOT_ID.to_string(), "manifest"]))?,
    })
}

pub(crate) fn verify_installed_release(folder: &Path, release: &BranchRelease) -> bool {
    read_manifest(folder).is_some_and(|text| verify_update(&text, release, UpdateCompletion::Installed).is_ok())
}

pub(crate) fn verified_shared_download(folder: &Path, app_info: &str) -> bool {
    parse_release(app_info, PUBLIC_BRANCH)
        .and_then(Result::ok)
        .is_some_and(|release| verify_installed_release(folder, &release))
}

pub(crate) fn verify_copied_download(cache: &Path, folder: &Path) -> io::Result<()> {
    let source = read_manifest(cache);
    if source.is_some() && read_manifest(folder) == source {
        return Ok(());
    }
    mark_repair(folder)?;
    Err(io::Error::other(
        "The server's Steam manifest does not match the verified shared download.",
    ))
}

fn read_manifest(folder: &Path) -> Option<String> {
    read_manifest_result(folder).ok().flatten()
}

fn read_manifest_result(folder: &Path) -> io::Result<Option<String>> {
    let name = format!("appmanifest_{APP_ID}.acf");
    let text = match std::fs::read_to_string(folder.join("steamapps").join(&name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => match cut_off_records(folder) {
            Some(records) => std::fs::read_to_string(records.join(&name)),
            None => return Ok(None),
        },
        result => result,
    };
    match text {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn manifest_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut parts = line.split('"').filter(|p| !p.trim().is_empty());
        parts.next()?.eq_ignore_ascii_case(key).then(|| parts.next().map(str::to_string))?
    })
}

/// True when Steam's record says the download finished and no file was taken from it since, so it is safe to copy to a server.
pub fn download_complete(folder: &Path) -> bool {
    !needs_repair(folder)
        && read_manifest(folder).is_some_and(|text| {
            let build = manifest_value(&text, "buildid");
            build.is_some()
                && build == manifest_value(&text, "TargetBuildID")
                && manifest_value(&text, "StateFlags").as_deref() == Some(FULLY_INSTALLED)
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn core_updates_and_folder_copies_preserve_managed_plugin_ownership() {
        let managed = vec!["Enabled".to_string(), "Disabled".to_string()];
        for name in [
            "ArkApi/Plugins/ENABLED/PluginInfo.json",
            r"arkapi\PLUGINS\disabled\Disabled.dll",
            "./ArkApi/Plugins/Disabled/config.json",
            ".hub-plugins/manifest.json",
            ".HUB-plugins.lock",
        ] {
            assert!(super::reserved_api_path(name, &managed), "{name}");
        }
        for name in [
            "ArkApi/Plugins/EnabledExtra/config.json",
            "ArkApi/Plugins/New/New.dll",
            "AsaApiLoader.exe",
        ] {
            assert!(!super::reserved_api_path(name, &managed), "{name}");
        }
        let root = crate::paths::TestDir::new("copy-plugin");
        let dir = root.join("Win64/ArkApi/Plugins/Shop");
        assert!(super::excluded_from_copy(&root.join("Win64/.hub-plugins"), false, &[]));
        assert!(super::managed_copy_target(&dir.join("bin/Shop.DLL"), true).unwrap());
        assert!(!super::managed_copy_target(&dir.join("local.sqlite"), true).unwrap());
    }

    #[test]
    fn install_copy_refuses_an_interrupted_plugin_transaction_before_copying() {
        use std::fs;
        let root = crate::paths::TestDir::new("plugin-copy-transaction");
        let source = root.join("source");
        let store = source.join("ShooterGame/Binaries/Win64/.hub-plugins");
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("intent.json"), b"pending").unwrap();
        fs::write(source.join("ordinary.ini"), b"unchanged").unwrap();
        let dest = root.join("destination");
        fs::create_dir(&dest).unwrap();
        let error = copy_install(&source, &dest, &[], &AtomicBool::new(false), |_| {}).unwrap_err();
        assert!(error.to_string().to_ascii_lowercase().contains("plugin"), "{error}");
        assert_eq!(fs::read_dir(dest).unwrap().count(), 0);
        assert_eq!(fs::read(store.join("intent.json")).unwrap(), b"pending");
    }
    use super::*;

    #[cfg(target_os = "linux")]
    fn linux_bootstrap(source: &Path, members: &[&str]) -> Vec<u8> {
        let tar = std::process::Command::new("/usr/bin/tar")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir(source)
            .args(["-czf", "-", "--"])
            .args(members)
            .output()
            .unwrap();
        assert!(tar.status.success());
        tar.stdout
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Downloads Valve's Linux bootstrap from the public CDN without executing it"]
    fn steamcmd_setup_live_linux_bootstrap() {
        let root = crate::paths::TestDir::new("steamcmd-linux-live");
        assert_eq!(download_steamcmd(&root).unwrap(), root.join("steamcmd.sh"));
        for member in STEAMCMD_MEMBERS {
            assert!(root.join(member).is_file());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn steamcmd_setup_stages_only_the_expected_linux_files_and_refuses_links() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = crate::paths::TestDir::new("steamcmd-linux-bootstrap");
        let source = root.join("source");
        let dir = root.join("destination");
        std::fs::create_dir_all(source.join("linux32")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        for member in STEAMCMD_MEMBERS {
            std::fs::write(source.join(member), member).unwrap();
        }
        let good = linux_bootstrap(&source, &STEAMCMD_MEMBERS);
        let nested = linux_bootstrap(&source, &["./steamcmd.sh", "./linux32/"]);
        let alternate = root.join("alternate");
        std::fs::create_dir(&alternate).unwrap();
        assert_eq!(
            install_steamcmd(nested.as_slice(), &alternate).unwrap(),
            alternate.join("steamcmd.sh")
        );
        let sentinel = root.join("keep");
        std::fs::write(&sentinel, b"keep").unwrap();
        symlink(&sentinel, dir.join(STEAMCMD_ARCHIVE)).unwrap();
        let launcher = dir.join("steamcmd.sh");
        std::fs::write(&launcher, b"old").unwrap();
        let mut duplicate = STEAMCMD_MEMBERS.to_vec();
        duplicate.push("steamcmd.sh");
        std::fs::remove_file(source.join("linux32/steamcmd")).unwrap();
        symlink(&sentinel, source.join("linux32/steamcmd")).unwrap();
        let linked = linux_bootstrap(&source, &STEAMCMD_MEMBERS);
        assert!(install_steamcmd(linked.as_slice(), &dir).is_err());
        std::fs::remove_file(source.join("linux32/steamcmd")).unwrap();
        std::fs::write(source.join("linux32/steamcmd"), b"regular").unwrap();
        for bad in [
            linux_bootstrap(&source, &duplicate),
            linux_bootstrap(&source, &STEAMCMD_MEMBERS[..4]),
            good[..good.len() / 2].to_vec(),
        ] {
            assert!(install_steamcmd(bad.as_slice(), &dir).is_err());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        symlink(&*root, dir.join("linux32")).unwrap();
        assert!(install_steamcmd(good.as_slice(), &dir).is_err());
        assert!(!root.join("steamcmd").exists());
        std::fs::remove_file(dir.join("linux32")).unwrap();
        std::fs::create_dir(dir.join("linux32")).unwrap();
        let link = dir.join("linux32/crashhandler.so");
        symlink(&sentinel, &link).unwrap();
        assert!(install_steamcmd(good.as_slice(), &dir).is_err());
        assert!(!dir.join("linux32/steamcmd").exists());
        assert_eq!(std::fs::read(&launcher).unwrap(), b"old");
        std::fs::remove_file(link).unwrap();
        assert_eq!(install_steamcmd(good.as_slice(), &dir).unwrap(), launcher);
        for member in STEAMCMD_MEMBERS {
            assert_eq!(std::fs::read(dir.join(member)).unwrap(), member.as_bytes());
        }
        assert_ne!(launcher.metadata().unwrap().permissions().mode() & 0o100, 0);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
        assert!(dir.join(STEAMCMD_ARCHIVE).is_symlink());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    }

    #[cfg(windows)]
    fn bootstrap_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use io::Write;
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for &(name, bytes) in entries {
            zip.start_file(
                name,
                zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    /// A small, real PE image. Neither it nor any downloaded program is executed.
    #[cfg(windows)]
    fn example_bootstrap() -> Vec<u8> {
        std::fs::read(crate::process::system_directory().unwrap().join("where.exe")).unwrap()
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "Downloads Valve's Windows bootstrap from the public CDN without executing it"]
    fn steamcmd_setup_live_windows_bootstrap() {
        let root = crate::paths::TestDir::new("steamcmd-live-bootstrap");
        let path = download_steamcmd(&root).unwrap();
        assert_eq!(path, root.join("steamcmd.exe"));
        assert!(windows_bootstrap(&std::fs::read(path).unwrap()));
        assert_eq!(std::fs::read_dir(&*root).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn steamcmd_setup_publishes_only_a_complete_windows_program() {
        let root = crate::paths::TestDir::new("steamcmd-bootstrap");
        let dir = root.join("SteamCMD");
        std::fs::create_dir_all(&dir).unwrap();
        let program = example_bootstrap();
        let path = dir.join("steamcmd.exe");
        for archive in [
            bootstrap_zip(&[]),
            bootstrap_zip(&[("different.exe", &program)]),
            bootstrap_zip(&[("../steamcmd.exe", &program)]),
            bootstrap_zip(&[("nested/steamcmd.exe", &program)]),
            bootstrap_zip(&[("steamcmd.exe", b"")]),
            bootstrap_zip(&[("steamcmd.exe", b"bad download")]),
            bootstrap_zip(&[("steamcmd.exe", &program[..program.len() / 2])]),
            bootstrap_zip(&[("steamcmd.exe", &program), ("STEAMCMD.EXE", &program)]),
        ] {
            assert!(install_steamcmd(archive.as_slice(), &dir).is_err());
            assert!(!path.exists() && !root.join("steamcmd.exe").exists());
        }
        let good = bootstrap_zip(&[("steamcmd.exe", &program), ("../other.txt", b"skip")]);
        assert_eq!(install_checked_steamcmd(good.as_slice(), &dir, |_, _| Ok(())).unwrap(), path);
        assert_eq!(std::fs::read(path).unwrap(), program);
        assert!(!root.join("other.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn steamcmd_setup_preserves_the_install_on_failed_download_or_publish() {
        use io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        struct Reset;
        impl Read for Reset {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        let dir = crate::paths::TestDir::new("steamcmd-retry");
        std::fs::create_dir(&*dir).unwrap();
        let path = dir.join("steamcmd.exe");
        std::fs::write(&path, b"old").unwrap();
        let program = example_bootstrap();
        let good = bootstrap_zip(&[("steamcmd.exe", &program)]);
        let short = &good[..good.len() / 2];
        assert!(install_steamcmd(short, &dir).is_err());
        assert_eq!(
            install_steamcmd(short.chain(Reset), &dir).unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
        assert!(install_steamcmd(bootstrap_zip(&[]).as_slice(), &dir).is_err());
        let mut bad_crc = good.clone();
        bad_crc[good.len() / 2] ^= 1;
        assert!(install_steamcmd(bad_crc.as_slice(), &dir).is_err());
        let busy = crate::engine::lock(turn_of(&path));
        assert!(install_steamcmd(good.as_slice(), &dir).is_err());
        drop(busy);
        // The fixture has a valid PE header but no Valve signature. Even a
        // valid Microsoft publisher must not be accepted as the Steam vendor.
        assert!(install_steamcmd(good.as_slice(), &dir).is_err());
        let held = std::fs::File::options().read(true).share_mode(0).open(&path).unwrap();
        assert!(install_checked_steamcmd(good.as_slice(), &dir, |_, _| Ok(())).is_err());
        drop(held);
        assert_eq!(std::fs::read_dir(&*dir).unwrap().count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(install_checked_steamcmd(good.as_slice(), &dir, |_, _| Ok(())).unwrap(), path);
        assert_eq!(std::fs::read(path).unwrap(), program);
    }

    const BRANCH_APPINFO: &str = include_str!("../tests/fixtures/steam-branches/appinfo.vdf");
    const BRANCH_FRESH: &str = include_str!("../tests/fixtures/steam-branches/clean.acf");
    const BRANCH_OLDER: &str = include_str!("../tests/fixtures/steam-branches/older.acf");
    const BRANCH_SWITCHED: &str = include_str!("../tests/fixtures/steam-branches/updated.acf");

    #[test]
    fn steam_branch_reads_the_mounted_branch() {
        assert_eq!(manifest_branch(BRANCH_FRESH), "public");
        assert_eq!(manifest_branch(BRANCH_SWITCHED), "public");
        let changed = BRANCH_OLDER.replacen("public_test_realm", "public", 1);
        assert_eq!(manifest_branch(&changed), "public_test_realm");
        assert!(update_branch_args(&changed, BranchUpdate::Keep).is_err());
        let pending = BRANCH_OLDER.replace(
            "\"MountedConfig\"\n\t{\n\t\t\"BetaKey\"\t\t\"public_test_realm\"",
            "\"MountedConfig\"\n\t{",
        );
        assert_eq!(manifest_branch(&pending), "public");
        assert!(update_branch_args(&pending, BranchUpdate::Keep).is_err());
        assert_eq!(
            manifest_branch(&BRANCH_OLDER.replacen("\"MountedConfig\"", "\"Other\"", 1)),
            "public_test_realm"
        );
    }

    #[test]
    fn steam_branch_compares_against_the_test_realm_build() {
        assert_eq!(app_info_build(BRANCH_APPINFO, "public_test_realm").as_deref(), Some("26164521"));
        assert_eq!(app_info_build(BRANCH_APPINFO, "public").as_deref(), Some("26749470"));
        assert_eq!(app_info_build(BRANCH_APPINFO, "unpublished"), None);
    }

    #[test]
    fn steam_branch_arguments_keep_public_implicit_and_switch_explicitly() {
        let folder = Path::new("server");
        let (_, ordinary_beta) = update_branch_args(BRANCH_SWITCHED, BranchUpdate::Keep).unwrap();
        let ordinary = arguments(folder, false, ordinary_beta.as_deref());
        assert!(!ordinary.iter().any(|arg| arg == "-beta"));
        let (_, switch) = update_branch_args(BRANCH_OLDER, BranchUpdate::SwitchToPublic).unwrap();
        assert_eq!(
            arguments(folder, true, switch.as_deref())[6 + 2 * usize::from(cfg!(target_os = "linux"))..],
            ["-beta", "public", "validate", "+quit"]
        );
        let (_, keep) = update_branch_args(BRANCH_OLDER, BranchUpdate::Keep).unwrap();
        assert_eq!(
            arguments(folder, false, keep.as_deref())[6 + 2 * usize::from(cfg!(target_os = "linux"))..],
            ["-beta", "public_test_realm", "+quit"]
        );
    }

    #[test]
    fn p5_steam_argument_prefix_matches_the_host() {
        let prefix: &[_] = if cfg!(target_os = "linux") {
            &["+@sSteamCmdForcePlatformType", "windows"]
        } else {
            &[]
        };
        let mut update = prefix.to_vec();
        update.extend([
            "+force_install_dir",
            "server",
            "+login",
            "anonymous",
            "+app_update",
            "2430930",
            "-beta",
            "public",
            "validate",
            "+quit",
        ]);
        assert_eq!(arguments(Path::new("server"), true, Some("public")), update);
        let mut rollback = prefix.to_vec();
        rollback.extend(["+login", "anonymous", "+download_depot", "2430930", "2430931", "99", "+quit"]);
        assert_eq!(depot_arguments("99"), rollback);
        #[cfg(target_os = "linux")]
        assert_eq!(build_arguments()[..2], prefix[..]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_steam_retries_missing_configuration_once_and_stops_on_disk_full() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::paths::TestDir::new("p5-steam-retry");
        let install = root.join("install");
        std::fs::create_dir_all(&install).unwrap();
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(
            &steamcmd,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' \"$*\" >> attempts\n",
                "if test -e disk-full; then\n",
                "  mkdir -p logs; echo 'Not enough disk space' >> logs/content_log.txt\n",
                "  echo \"Error! App '2430930' state is 0x202 after update job.\"\n",
                "elif test -e repeat || test \"$7 $8\" != '+app_info_update 1'; then\n",
                "  echo \"ERROR! Failed to install app '2430930' (Missing configuration)\"\n",
                "else\n",
                "  echo \"Success! App '2430930' fully installed.\"\n",
                "fi\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&steamcmd, std::fs::Permissions::from_mode(0o700)).unwrap();
        let attempts = root.join("attempts");
        let cancel = AtomicBool::new(false);
        let mut log = Vec::new();
        update(&steamcmd, &install, true, 1, &cancel, |line| log.push(line)).unwrap();
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().lines().count(), 2);
        assert!(log.iter().any(|line| line.contains("Retrying after refreshing app information")));
        std::fs::remove_file(&attempts).unwrap();
        std::fs::write(root.join("repeat"), "").unwrap();
        let error = update(&steamcmd, &install, false, 3, &cancel, |_| {}).unwrap_err();
        assert!(error.to_string().contains("Missing configuration"));
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().lines().count(), 2);
        std::fs::remove_file(&attempts).unwrap();
        std::fs::write(root.join("disk-full"), "").unwrap();
        let error = update(&steamcmd, &install, false, 3, &cancel, |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(std::fs::read_to_string(&attempts).unwrap().lines().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_steam_silent_validate_that_is_writing_keeps_running() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::paths::TestDir::new("p5-silent");
        let install = root.join("install");
        std::fs::create_dir_all(&install).unwrap();
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(
            &steamcmd,
            concat!(
                "#!/bin/sh\n",
                "for n in 1 2 3 4 5 6 7 8; do\n",
                "  dd if=/dev/zero of=validate.tmp bs=1M count=20 2>/dev/null; sleep 0.2\n",
                "done\n",
                "echo \"Success! App '2430930' fully installed.\"\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&steamcmd, std::fs::Permissions::from_mode(0o700)).unwrap();
        let patience = Patience {
            still: Duration::from_millis(1200),
            ..PATIENCE
        };
        update_with(&steamcmd, &install, true, 1, &AtomicBool::new(false), &patience, |_| {}).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_steam_depot_completion_preserves_spaces_in_the_reported_path() {
        assert_eq!(
            depot_download_path("Depot download complete : \"/srv/Ark Server Hub/steamapps/content\" (123 bytes)"),
            Some(Path::new("/srv/Ark Server Hub/steamapps/content"))
        );
        assert_eq!(depot_download_path("Depot download complete : /unquoted"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_rollback_leaves_staging_untouched_while_another_job_holds_the_lock() {
        let root = crate::paths::TestDir::new("p5-rollback-lock");
        std::fs::create_dir_all(&*root).unwrap();
        let steamcmd = root.join("steamcmd.sh");
        let staging = depot_folder(&steamcmd);
        fresh_staging(&root, &staging, &[], &mut |_| {}).unwrap();
        let sentinel = staging.join("active-download");
        std::fs::write(&sentinel, b"keep").unwrap();
        let held = conpty::steamcmd_lock(&root).unwrap();
        let error = rollback(
            &steamcmd,
            &root.join("install"),
            Vec::new,
            "10",
            1,
            &AtomicBool::new(false),
            |_| {},
            |_| {},
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
        drop(held);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_rollback_copies_and_cleans_the_reported_depot_under_lock() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::paths::TestDir::new("p5-rollback-depot");
        std::fs::create_dir_all(&*root).unwrap();
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(
            &steamcmd,
            concat!(
                "#!/bin/sh\n",
                "depot=\"$PWD/steamapps/content/app_2430930/other depot\"\n",
                "mkdir -p \"$depot/ShooterGame\"\n",
                "printf old > \"$depot/ShooterGame/program\"\n",
                "printf 'Depot download complete : \"%s\" (manifest 10)\\n' \"$depot\"\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&steamcmd, std::fs::Permissions::from_mode(0o700)).unwrap();
        let install = root.join("install");
        let program = install.join("ShooterGame/program");
        let checked = std::cell::Cell::new(false);
        let protected = || {
            if program.exists() {
                assert_eq!(conpty::steamcmd_lock(&root).unwrap_err().kind(), io::ErrorKind::WouldBlock);
                checked.set(true);
            }
            Vec::new()
        };
        rollback(&steamcmd, &install, protected, "10", 1, &AtomicBool::new(false), |_| {}, |_| {}).unwrap();
        assert_eq!(std::fs::read(program).unwrap(), b"old");
        assert!(checked.get(), "checked the lock after the copy");
        assert!(!depot_folder(&steamcmd).with_file_name("other depot").exists());
        assert!(!depot_folder(&steamcmd).exists());
        assert!(conpty::steamcmd_lock(&root).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_wc_rollback_refuses_a_preexisting_unmarked_reported_depot() {
        use std::os::unix::fs::PermissionsExt;

        let root = crate::paths::TestDir::new("rollback-existing-depot");
        let steamcmd = root.join("steamcmd.sh");
        let depot = depot_folder(&steamcmd).with_file_name("other");
        std::fs::create_dir_all(depot.join("ShooterGame")).unwrap();
        let program = depot.join("ShooterGame/program");
        std::fs::write(&program, b"existing").unwrap();
        std::fs::write(
            &steamcmd,
            "#!/bin/sh\nprintf 'Depot download complete : \"%s\" (manifest 10)\\n' \"$PWD/steamapps/content/app_2430930/other\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&steamcmd, std::fs::Permissions::from_mode(0o700)).unwrap();
        let install = root.join("install");
        let mut lines = Vec::new();
        let result = rollback(
            &steamcmd,
            &install,
            Vec::new,
            "10",
            1,
            &AtomicBool::new(false),
            |line| lines.push(line),
            |_| {},
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&program).unwrap(), b"existing");
        assert!(!install.join("ShooterGame/program").exists());
        assert!(lines.iter().any(|line| line.contains("left in place")));

        std::fs::write(depot.join(STAGING_MARK), b"").unwrap();
        rollback(&steamcmd, &install, Vec::new, "10", 1, &AtomicBool::new(false), |_| {}, |_| {}).unwrap();
        assert_eq!(std::fs::read(install.join("ShooterGame/program")).unwrap(), b"existing");
        assert!(!depot.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "downloads SteamCMD and queries Valve as an unprivileged user with P5_NATIVE_ROOT set"]
    fn p5_native_steamcmd_app_info() {
        let root = PathBuf::from(std::env::var_os("P5_NATIVE_ROOT").expect("set P5_NATIVE_ROOT to an isolated directory"));
        let dir = root.join("steamcmd");
        let program = download_steamcmd(&dir).unwrap();
        let args = steam_arguments(["+login", "anonymous", "+app_info_print", "2430930", "+quit"].map(String::from));
        let mut output = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(300);
        let code = conpty::run(
            &program,
            &args,
            &dir,
            &AtomicBool::new(false),
            |_, _| Instant::now() >= deadline,
            |bytes| output.extend_from_slice(bytes),
        )
        .unwrap();
        let text = String::from_utf8_lossy(&output);
        println!("{program:?} {args:?} exited {code}\n{text}");
        assert!(Instant::now() < deadline, "SteamCMD app-info check timed out");
        assert!(
            app_info_build(&text, "public").is_some(),
            "SteamCMD did not return the public build"
        );
    }

    #[test]
    fn steam_branch_rejects_password_protected_releases() {
        let protected = BRANCH_APPINFO.replace("\"buildid\"\t\t\"26164521\"", "\"buildid\" \"26164521\" \"pwdrequired\" \"1\"");
        assert_eq!(app_info_build(&protected, "public_test_realm"), None);
        let error = parse_release(&protected, "public_test_realm").unwrap().unwrap_err();
        assert!(error.to_string().contains("Password-protected Steam branches are unsupported."));
    }

    #[cfg(windows)]
    #[test]
    fn steam_branch_download_uses_the_release_known_before_steam_goes_offline() {
        let root = crate::paths::scratch("steam-release-offline");
        let steamcmd = root.join("steamcmd.bat");
        let folder = root.join("server");
        let records = folder.join("steamapps");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(records.join("appmanifest_2430930.acf"), BRANCH_OLDER.replace("26164521", "1")).unwrap();
        std::fs::write(root.join("appinfo.vdf"), BRANCH_APPINFO).unwrap();
        std::fs::write(root.join("manifest.acf"), BRANCH_OLDER).unwrap();
        std::fs::write(
            &steamcmd,
            concat!(
                "@echo off\r\n",
                "if \"%~1\"==\"+login\" (type \"%~dp0appinfo.vdf\" 2>nul & exit /b 0)\r\n",
                "copy /y \"%~dp0manifest.acf\" \"%~2\\steamapps\\appmanifest_2430930.acf\" >nul\r\n",
                "del \"%~dp0appinfo.vdf\"\r\n",
                "echo Success! App '2430930' fully installed.\r\n",
            ),
        )
        .unwrap();
        let (result, _) = update_marked_for(
            &steamcmd,
            &folder,
            false,
            1,
            &AtomicBool::new(false),
            BranchUpdate::Keep,
            None,
            |_| {},
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(installed_build(&folder).as_deref(), Some("26164521"));
        assert!(!needs_repair(&folder));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn steam_branch_already_current_still_needs_the_requested_build_and_depot() {
        let stable = parse_release(BRANCH_APPINFO, "public").unwrap().unwrap();
        let stale = verify_update(BRANCH_OLDER, &stable, UpdateCompletion::AlreadyCurrent).unwrap_err();
        assert!(stale.get_ref().unwrap().is::<StaleSteamBuild>());
        verify_update(BRANCH_SWITCHED, &stable, UpdateCompletion::Installed).unwrap();
        let wrong_depot = BRANCH_SWITCHED.replace("6268348989345964786", "2129055993456720667");
        let error = verify_update(&wrong_depot, &stable, UpdateCompletion::Installed).unwrap_err();
        assert!(error.to_string().contains("installed server depot"));
        let wrong_branch = BRANCH_SWITCHED.replace("\"public\"", "\"public_test_realm\"");
        assert!(verify_update(&wrong_branch, &stable, UpdateCompletion::Installed).is_err());
    }

    #[test]
    fn copy_preserves_unrelated_part_sibling_on_success_and_failure() {
        let root = crate::paths::scratch("copy-part");
        let from = root.join("source");
        let to = root.join("target");
        let part = root.join("target.part");
        std::fs::write(&from, b"copy").unwrap();
        std::fs::write(&part, b"unrelated").unwrap();
        let job = CopyJob {
            from: from.clone(),
            to: to.clone(),
            size: 4,
            previous: 0,
        };
        copy_file(&job).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"copy");
        std::fs::remove_file(from).unwrap();
        assert!(copy_file(&job).is_err());
        assert_eq!(std::fs::read(&to).unwrap(), b"copy");
        assert_eq!(std::fs::read(&part).unwrap(), b"unrelated");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manifest_ids_are_digits_only() {
        assert!(valid_manifest("7446653805587132323"));
        assert!(valid_manifest("1"));
        for bad in ["", " ", "12 34", "12a", "-5", "1;quit", "+quit", "123456789012345678901"] {
            assert!(!valid_manifest(bad), "{bad:?}");
        }
    }

    #[test]
    fn leftover_steamcmds_are_ended_one_by_one_and_counted() {
        let mut waiting = vec![30, 20, 10];
        let mut ended = Vec::new();
        let count = end_leftovers(|| waiting.pop(), |pid| ended.push(pid));
        assert_eq!((count, ended), (3, vec![10, 20, 30]));
        assert_eq!(end_leftovers(|| None, |_| panic!("nothing to end")), 0);
    }

    #[test]
    fn a_leftover_that_will_not_end_is_given_up_on() {
        let mut tries = 0;
        let count = end_leftovers(|| Some(7), |_| tries += 1);
        assert_eq!((count, tries), (1, 1), "found again straight after, so not tried over and over");
        let mut next = 0;
        let count = end_leftovers(
            || {
                next += 1;
                Some(next)
            },
            |_| {},
        );
        assert_eq!(count, LEFTOVER_MOST, "a flood can't hold an update up either");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_steamcmd_path_with_nothing_running_closes_nothing() {
        let mut lines = Vec::new();
        clear_leftovers(Path::new("C:/hub-test-no-such-steamcmd/steamcmd.exe"), &mut |line| lines.push(line));
        assert!(lines.is_empty());
    }

    #[test]
    fn depot_download_arguments_are_anonymous() {
        let args = depot_arguments("99");
        let first = 2 * usize::from(cfg!(target_os = "linux"));
        assert_eq!(
            args[first..],
            ["+login", "anonymous", "+download_depot", "2430930", "2430931", "99", "+quit"]
        );
    }

    #[test]
    fn rollback_never_clears_a_depot_folder_holding_a_server() {
        let root = std::env::temp_dir().join(format!("hub-depot-staging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let steamcmd = root.join("steamcmd").join("steamcmd.exe");
        let content = depot_folder(&steamcmd);
        let target = root.join("target");
        std::fs::create_dir_all(content.join("ShooterGame")).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let rollback = |protected: &[PathBuf]| {
            rollback(
                &steamcmd,
                &target,
                || protected.to_vec(),
                "123",
                1,
                &AtomicBool::new(false),
                |_| {},
                |_| {},
            )
        };
        // A server adopted in place from the depot folder.
        assert!(rollback(std::slice::from_ref(&content))
            .unwrap_err()
            .to_string()
            .contains("which a server uses"));
        assert!(
            rollback(&[content.join("ShooterGame").join("Saved")]).is_err(),
            "or its backups in it"
        );
        // Files this app didn't put there, even when no server is known to use them.
        assert!(rollback(&[]).unwrap_err().to_string().contains("didn't put there"));
        assert!(content.join("ShooterGame").is_dir(), "nothing was cleared");
        let home = steamcmd.parent().unwrap();
        let quiet = &mut |_| {};
        assert!(
            staging_problem(home, &content, std::slice::from_ref(&target), quiet).is_err(),
            "not this app's"
        );
        std::fs::write(content.join(STAGING_MARK), b"").unwrap();
        assert_eq!(staging_problem(home, &content, std::slice::from_ref(&target), quiet), Ok(()));
        // A junction leading the download folder out of SteamCMD's.
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(home.join("steamapps")).unwrap();
        if crate::paths::junction(&home.join("steamapps"), &outside) {
            assert!(staging_problem(home, &content, &[], quiet).is_err());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn p5_wc_rollback_success_survives_a_locked_staging_file() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = crate::paths::TestDir::new("rollback-locked-cleanup");
        let content = depot_folder(&root.join("steamcmd.exe"));
        std::fs::create_dir_all(&content).unwrap();
        std::fs::write(content.join(STAGING_MARK), b"").unwrap();
        let file = content.join("locked");
        let locked = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let mut notes = Vec::new();
        let result = finish_rollback(Ok(()), &root, &content, &[], &mut |line| notes.push(line));
        drop(locked);
        assert!(file.exists());
        assert!(notes.iter().any(|line| line.contains("left in place")));
        result.unwrap();
    }

    #[test]
    fn each_clearing_reads_the_servers_again_and_an_empty_folder_is_no_bar() {
        let root = std::env::temp_dir().join(format!("hub-depot-recheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let steamcmd = root.join("steamcmd").join("steamcmd.exe");
        let (content, target) = (depot_folder(&steamcmd), root.join("target"));
        std::fs::create_dir_all(content.join("ShooterGame")).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(content.join(STAGING_MARK), b"").unwrap();
        // A server is adopted from the folder once the rollback has begun.
        let asked = std::cell::Cell::new(0);
        let adopted = content.join("ShooterGame");
        let protected = || {
            asked.set(asked.get() + 1);
            if asked.get() == 1 {
                Vec::new()
            } else {
                vec![adopted.clone()]
            }
        };
        let mut lines = Vec::new();
        assert!(rollback(
            &steamcmd,
            &target,
            protected,
            "123",
            1,
            &AtomicBool::new(false),
            |line| lines.push(line),
            |_| {}
        )
        .is_err());
        assert!(asked.get() >= 3, "asked before the start, the attempt and the clearing after");
        assert!(adopted.is_dir(), "neither the attempt nor the clearing after took it");
        assert!(lines.iter().any(|line| line.contains("left in place")), "{lines:?}");
        // An empty folder, as SteamCMD may leave, holds nothing to lose.
        std::fs::remove_dir_all(&content).unwrap();
        std::fs::create_dir_all(&content).unwrap();
        let home = steamcmd.parent().unwrap();
        assert_eq!(staging_problem(home, &content, &[], &mut |_| {}), Ok(()));
        // A server folder that can't be read, far from it, is named but doesn't stop a rollback.
        let (gone, dead) = (root.join("gone"), root.join("elsewhere").join("dead"));
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::create_dir_all(dead.parent().unwrap()).unwrap();
        if crate::paths::junction(&dead, &gone) {
            std::fs::remove_dir(&gone).unwrap();
            let mut lines = Vec::new();
            assert_eq!(
                staging_problem(home, &content, std::slice::from_ref(&dead), &mut |line| lines.push(line)),
                Ok(())
            );
            assert!(lines.len() == 1 && lines[0].contains("couldn't be checked"), "{lines:?}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn depot_folder_is_steamcmds_own() {
        assert_eq!(
            depot_folder(Path::new("C:/s/steamcmd.exe")),
            Path::new("C:/s")
                .join("steamapps")
                .join("content")
                .join("app_2430930")
                .join("depot_2430931")
        );
    }

    #[test]
    fn manifest_goes_in_the_depot_record_only() {
        let record = "\"AppState\"
{
	\"InstalledDepots\"
	{
		\"2430931\"
		{
			\"manifest\"		\"111\"
		}
	}
	\"manifest\"		\"222\"
}
";
        let changed = with_manifest(record, "999");
        assert!(
            changed.contains(
                "\"manifest\"		\"999\"
		}"
            ) && changed.contains("\"222\"")
                && !changed.contains("\"111\"")
        );
        let without = "\"AppState\"\n{\n\t\"SharedDepots\"\n\t{\n\t\t\"2430931\"\t\t\"228990\"\n\t}\n\t\"manifest\"\t\t\"222\"\n}\n";
        assert_eq!(with_manifest(without, "999"), without, "no depot block, nothing changes");
    }

    #[test]
    fn a_failed_depot_download_is_caught_whatever_the_exit_code() {
        assert!(depot_failed("Depot download failed : Missing Manifest Request Code"));
        assert!(depot_failed("ERROR! Download item 2430931 failed (Failure)."));
        assert!(!depot_failed(
            "Depot download complete : \"C:\\s\\steamapps\\content\\app_2430930\\depot_2430931\" (manifest 1)"
        ));
    }

    #[test]
    fn a_depot_requires_a_positive_completion_and_rejects_an_unterminated_error() {
        let root = std::env::temp_dir().join(format!(
            "hub-depot-verdict-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(root.join("ShooterGame")).unwrap();
        let cancel = AtomicBool::new(false);
        let verdict = |output: &[u8]| {
            let mut terminal = Terminal::default();
            let mut outcome = DepotOutcome::default();
            terminal
                .feed(output)
                .into_iter()
                .chain(terminal.finish())
                .for_each(|line| outcome.line(&line));
            outcome
        };
        assert!(!verdict(b"preparing partial depot\n").ready(&root, &cancel));
        let failure = verdict(b"Depot download complete\nError! failed to download final chunk");
        assert!(!failure.ready(&root, &cancel));
        assert!(failure.problem.unwrap().contains("final chunk"));
        let complete = verdict(b"Depot download complete");
        // This holds regardless of the exit code.
        assert!(complete.ready(&root, &cancel));
        cancel.store(true, Ordering::Relaxed);
        assert!(!complete.ready(&root, &cancel));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn steamcmds_last_word_on_the_update_beats_its_exit_code_and_an_earlier_success() {
        let finished = |lines: &[&str]| lines.iter().fold(None, |outcome, line| update_outcome(line).or(outcome)) == Some(true);
        let success = "Success! App '2430930' fully installed.";
        let error = "Error! App '2430930' state is 0x6 after update job.";
        assert!(
            !finished(&["Update state (0x61) downloading, progress: 99.00 (1 / 1)", error]),
            "whatever the exit code"
        );
        assert!(
            !finished(&[success, "ERROR! Failed to install app '2430930' (Disk write failure)"]),
            "an earlier success then an error"
        );
        assert!(finished(&[error, success]), "a later success");
    }

    #[test]
    fn a_last_error_line_with_no_line_break_still_counts() {
        let mut terminal = Terminal::default();
        let error = "Error! App '2430930' state is 0x6 after update job.";
        let mut lines = terminal.feed(format!("Success! App '2430930' fully installed.\r\n{error}").as_bytes());
        lines.extend(terminal.finish());
        assert_eq!(lines.last().map(String::as_str), Some(error));
        assert!(terminal.finish().is_empty(), "nothing is given twice");
    }

    #[test]
    fn an_api_update_keeps_existing_settings_files_only() {
        let win64 = std::env::temp_dir().join(format!("arkapi-keep-{}", std::process::id()));
        std::fs::create_dir_all(win64.join("ArkApi")).unwrap();
        std::fs::write(win64.join("ArkApi").join("config.json"), "{}").unwrap();
        std::fs::write(win64.join("ArkApi").join("AsaApi.dll"), "old").unwrap();
        std::fs::write(win64.join("ArkApi").join("PluginInfo.json"), "{}").unwrap();
        assert!(
            !keeps_own_settings(&win64, &Path::new("ArkApi").join("PluginInfo.json").to_string_lossy()),
            "only settings are kept"
        );
        let config = Path::new("ArkApi").join("config.json");
        assert!(keeps_own_settings(&win64, &config.to_string_lossy()));
        assert!(
            !keeps_own_settings(&win64, &Path::new("ArkApi").join("AsaApi.dll").to_string_lossy()),
            "program files are replaced"
        );
        assert!(
            !keeps_own_settings(
                &win64,
                &Path::new("ArkApi")
                    .join("Plugins")
                    .join("New")
                    .join("config.json")
                    .to_string_lossy()
            ),
            "a new plugin's settings arrive"
        );
        let _ = std::fs::remove_dir_all(&win64);
    }

    #[cfg(windows)]
    #[test]
    fn api_preparation_refuses_missing_components_and_changed_bytes() {
        let (root, win64, archive) = api_fixture("api-prepare");
        let release = ApiRelease {
            version: "2.11".into(),
            url: String::new(),
            sha256: None,
            problem: None,
        };
        let incomplete = root.join("incomplete.zip");
        crate::backup::zip_of(
            &incomplete,
            [("AsaApiLoader.exe", b"new")],
            None,
            zip::write::SimpleFileOptions::default(),
        );
        assert!(PreparedApi::read(&release, std::fs::File::open(incomplete).unwrap()).is_err());
        assert!(PreparedApi::read(&release, &b"not a zip"[..]).is_err());
        let mut stale = release.clone();
        stale.problem = Some("offline".into());
        assert!(PreparedApi::read(&stale, std::fs::File::open(&archive).unwrap()).is_err());
        let wrong = ApiRelease {
            sha256: Some("0".repeat(64)),
            ..release.clone()
        };
        assert!(PreparedApi::read(&wrong, std::fs::File::open(&archive).unwrap()).is_err());
        let server = crate::config::Server {
            endpoint: "api-prepare".into(),
            use_server_api: true,
            ..Default::default()
        };
        let engine = crate::engine::Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.live()[0].state = crate::engine::State::Running;
        engine.prepare_api_restart(0, &server, 0, &stale);
        assert_eq!(engine.state_of(0), Some(crate::engine::State::Running));
        assert!(engine.live()[0].api_problem.as_ref().unwrap().contains("offline"));
        let ready = PreparedApi::read(&release, std::fs::File::open(&archive).unwrap()).unwrap();
        let file = ready.path.clone();
        std::fs::write(&file, b"changed").unwrap();
        assert!(ready.install(&win64).is_err());
        drop(ready);
        assert!(!file.exists());
        assert_eq!(api_read(&win64, "AsaApiLoader.exe").as_deref(), Some("old"));
        let ready = PreparedApi::read(&release, std::fs::File::open(&archive).unwrap()).unwrap();
        assert_eq!(ready.install(&win64).unwrap(), "2.11");
        assert_eq!(api_read(&win64, "AsaApiLoader.exe").as_deref(), Some("new"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// An install with an old API, and a zip of a new one, its loader first.
    #[cfg(windows)]
    pub(super) fn api_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (win64, archive) = (root.join("Win64"), root.join("api.zip"));
        std::fs::create_dir_all(win64.join("ArkApi")).unwrap();
        for file in ["AsaApiLoader.exe", "ArkApi/AsaApi.dll", "ArkApi/config.json"] {
            std::fs::write(win64.join(file), "old").unwrap();
        }
        let files = [
            "AsaApiLoader.exe",
            "ArkApi/AsaApi.dll",
            "ArkApi/Plugins/New/New.dll",
            "ArkApi/config.json",
        ];
        crate::backup::zip_of(
            &archive,
            files.into_iter().map(|file| (file, b"new")),
            None,
            zip::write::SimpleFileOptions::default(),
        );
        (root, win64, archive)
    }

    #[cfg(windows)]
    fn api_read(win64: &Path, file: &str) -> Option<String> {
        std::fs::read_to_string(win64.join(file)).ok()
    }

    #[cfg(windows)]
    #[test]
    fn an_api_install_that_cannot_replace_one_file_changes_none() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, win64, archive) = api_fixture("api-locked");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(win64.join("ArkApi").join("AsaApi.dll"))
            .unwrap();
        assert!(unpack_api(&archive, &win64).is_err());
        assert_eq!(
            api_read(&win64, "AsaApiLoader.exe").as_deref(),
            Some("old"),
            "a mix of two releases"
        );
        assert_eq!(api_read(&win64, "ArkApi/AsaApi.dll").as_deref(), Some("old"));
        assert_eq!(api_read(&win64, "ArkApi/Plugins/New/New.dll"), None);
        assert_eq!(std::fs::read_dir(&win64).unwrap().count(), 2, "nothing left over");
        drop(held);
        unpack_api(&archive, &win64).unwrap();
        for file in ["AsaApiLoader.exe", "ArkApi/AsaApi.dll", "ArkApi/Plugins/New/New.dll"] {
            assert_eq!(api_read(&win64, file).as_deref(), Some("new"), "{file}");
        }
        assert_eq!(
            api_read(&win64, "ArkApi/config.json").as_deref(),
            Some("old"),
            "the server's own settings stay"
        );
        assert_eq!(std::fs::read_dir(&win64).unwrap().count(), 2, "nothing left over");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_api_install_cut_off_halfway_is_put_back_before_a_start() {
        let (root, win64, archive) = api_fixture("api-cut");
        // As left by the app closing with the loader and a new plugin in place and the DLL only moved aside.
        let stage = win64.join(format!("{API_STAGE}0123456789abcdef"));
        crate::backup::extract(&archive, &stage.join("new"), |name| keeps_own_settings(&win64, name)).unwrap();
        let files = [
            ("AsaApiLoader.exe", true),
            ("ArkApi/Plugins/New/New.dll", false),
            ("ArkApi/AsaApi.dll", true),
        ];
        std::fs::write(stage.join(API_PLAN), serde_json::to_vec(&files).unwrap()).unwrap();
        std::fs::create_dir_all(stage.join("old").join("ArkApi")).unwrap();
        std::fs::create_dir_all(win64.join("ArkApi").join("Plugins").join("New")).unwrap();
        for file in ["AsaApiLoader.exe", "ArkApi/AsaApi.dll"] {
            std::fs::rename(win64.join(file), stage.join("old").join(file)).unwrap();
        }
        for file in ["AsaApiLoader.exe", "ArkApi/Plugins/New/New.dll"] {
            std::fs::rename(stage.join("new").join(file), win64.join(file)).unwrap();
        }
        // While it can't be put right, that is said and nothing is forgotten.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(stage.join("old").join("AsaApiLoader.exe"))
                .unwrap();
            assert!(recover_server_api(&win64).is_err());
            assert!(stage.join(API_PLAN).is_file());
        }
        recover_server_api(&win64).unwrap();
        assert_eq!(api_read(&win64, "AsaApiLoader.exe").as_deref(), Some("old"));
        assert_eq!(api_read(&win64, "ArkApi/AsaApi.dll").as_deref(), Some("old"));
        assert_eq!(api_read(&win64, "ArkApi/Plugins/New/New.dll"), None);
        assert!(!stage.exists());
        recover_server_api(&root.join("not-there")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_api_folder_linked_to_another_drive_still_updates_whole_or_not_at_all() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, win64, archive) = api_fixture("api-drive");
        OTHER_DRIVE.set(true);
        // One file can't be replaced: the rest is put back, and that file is named.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(win64.join("ArkApi").join("AsaApi.dll"))
            .unwrap();
        let error = unpack_api(&archive, &win64).unwrap_err().to_string();
        assert!(error.contains("AsaApi.dll") && error.contains("link to another drive"), "{error}");
        drop(held);
        assert_eq!(
            (
                api_read(&win64, "AsaApiLoader.exe").as_deref(),
                api_read(&win64, "ArkApi/AsaApi.dll").as_deref()
            ),
            (Some("old"), Some("old"))
        );
        assert_eq!(api_read(&win64, "ArkApi/Plugins/New/New.dll"), None);
        assert_eq!(std::fs::read_dir(&win64).unwrap().count(), 2, "nothing left over");
        unpack_api(&archive, &win64).unwrap();
        for file in ["AsaApiLoader.exe", "ArkApi/AsaApi.dll", "ArkApi/Plugins/New/New.dll"] {
            assert_eq!(api_read(&win64, file).as_deref(), Some("new"), "{file}");
        }
        assert_eq!(std::fs::read_dir(&win64).unwrap().count(), 2, "nothing left over");
        // Cut off between a copy and taking its source away, which a rename never is: both are there.
        let stage = win64.join(format!("{API_STAGE}0123456789abcdef"));
        std::fs::create_dir_all(stage.join("old")).unwrap();
        std::fs::create_dir_all(stage.join("new")).unwrap();
        std::fs::write(stage.join("old").join("AsaApiLoader.exe"), "new").unwrap();
        std::fs::write(stage.join("new").join("added.dll"), "added").unwrap();
        std::fs::write(win64.join("added.dll"), "added").unwrap();
        std::fs::write(stage.join(API_PLAN), r#"[["AsaApiLoader.exe",true],["added.dll",false]]"#).unwrap();
        recover_server_api(&win64).unwrap();
        assert_eq!(api_read(&win64, "AsaApiLoader.exe").as_deref(), Some("new"));
        assert!(!win64.join("added.dll").exists() && !stage.exists());
        OTHER_DRIVE.set(false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_download_that_is_not_the_listed_file_is_refused() {
        let file = std::env::temp_dir().join(format!("hub-api-hash-{}", std::process::id()));
        std::fs::write(&file, "abc").unwrap();
        // The SHA-256 of "abc" (FIPS 180-2).
        assert!(check_download(&file, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").is_ok());
        assert!(check_download(&file, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ae").is_err());
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn only_a_rename_to_another_drive_falls_back_to_a_copy() {
        assert!(other_drive(&io::ErrorKind::CrossesDevices.into()));
        assert!(
            !other_drive(&io::ErrorKind::AlreadyExists.into()),
            "Linux's error 17 is a name taken, not another drive"
        );
        #[cfg(windows)]
        assert!(other_drive(&io::Error::from_raw_os_error(17)), "ERROR_NOT_SAME_DEVICE");
        #[cfg(unix)]
        assert!(!other_drive(&io::Error::from_raw_os_error(17)), "EEXIST");
    }

    #[test]
    fn api_zip_names_never_repeat() {
        let names: std::collections::HashSet<String> = (0..100).map(|_| unique_zip_name()).collect();
        assert_eq!(names.len(), 100);
        assert!(names.iter().all(|n| n.starts_with("asa-api-") && n.ends_with(".zip")));
    }

    #[test]
    fn github_is_left_alone_for_as_long_as_it_asks() {
        let now = chrono::DateTime::from_timestamp(1_000_000, 0).unwrap();
        let reset = "1000600";
        assert_eq!(
            github_wait(403, Some("60"), Some(reset), now),
            Duration::from_secs(65),
            "its own wait comes first"
        );
        assert_eq!(
            github_wait(503, Some("Mon, 12 Jan 1970 13:47:40 GMT"), None, now),
            Duration::from_secs(65),
            "the wait can be a date"
        );
        assert_eq!(github_wait(403, None, Some(reset), now), Duration::from_secs(605));
        assert_eq!(github_wait(429, None, Some(reset), now), Duration::from_secs(605));
        assert_eq!(
            github_wait(500, None, Some(reset), now),
            API_RETRY,
            "a reset time only counts for a refusal"
        );
        assert_eq!(
            github_wait(403, None, Some("999999"), now),
            API_RETRY,
            "a time already gone is no use"
        );
        assert_eq!(github_wait(403, Some("soon"), Some("never"), now), API_RETRY);
        assert_eq!(github_wait(404, None, None, now), API_RETRY);
        assert_eq!(
            github_wait(403, Some("9223372036854775807"), None, now),
            API_MAX_WAIT,
            "a silly wait is bounded and mustn't overflow"
        );
        let instant = Instant::now();
        assert_eq!(
            pause_deadline(instant, Duration::from_secs(i64::MAX as u64)).saturating_duration_since(instant),
            API_MAX_WAIT,
            "pause_deadline must not panic on huge durations"
        );
    }

    #[test]
    fn a_copy_only_needs_room_for_what_grows_and_what_is_being_replaced() {
        let dir = std::env::temp_dir().join(format!("hub-room-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("old"), b"abc").unwrap();
        let job = |name: &str, size| CopyJob {
            from: PathBuf::new(),
            to: dir.join(name),
            size,
            previous: std::fs::metadata(dir.join(name)).map_or(0, |m| m.len()),
        };
        assert_eq!(space_needed(&[job("old", 5), job("new", 4)]), 2 + 4 + 3);
        assert_eq!(
            space_needed(&[job("old", 2)]),
            2,
            "a file that shrinks needs no more than its own size"
        );
        assert_eq!(space_needed(&[]), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_limit_github_set_outlasts_a_shorter_failure() {
        assert_eq!(pause_api(Duration::from_secs(600), "limit".into()), "limit");
        assert_eq!(pause_api(Duration::from_secs(1), "dropped".into()), "limit");
        assert_eq!(known_api_release(), Some(Err("limit".to_string())));
        assert!(api_retry_in() > Duration::from_secs(500));
        let release = ApiRelease {
            version: "1.2".into(),
            url: "file.zip".into(),
            sha256: None,
            problem: None,
        };
        if let Some(old) = Instant::now().checked_sub(API_FRESH * 2) {
            crate::engine::lock(&API).latest = Some((old, release.clone()));
            let kept = known_api_release().unwrap().unwrap();
            assert_eq!(
                (kept.version.as_str(), kept.problem.as_deref()),
                ("1.2", Some("limit")),
                "the last answer outlives a failure"
            );
        }
        crate::engine::lock(&API).latest = Some((Instant::now(), release.clone()));
        assert_eq!(known_api_release(), Some(Ok(release)), "a fresh answer needs no excuse");
        clear_api_check();
    }

    fn clear_api_check() {
        let mut check = crate::engine::lock(&API);
        check.latest = None;
        check.paused = None;
    }

    #[test]
    fn steam_terminal_bounds_partial_sequences_and_lines() {
        let mut terminal = Terminal::default();
        terminal.feed(b"\x1b]");
        terminal.feed(&vec![b'x'; 100_000]);
        assert!(terminal.pending.len() <= Terminal::MAX_ESCAPE);
        assert!(terminal.feed(b"\x07").is_empty());
        terminal.feed(&vec![b'a'; 100_000]);
        assert_eq!(terminal.finish()[0].len(), Terminal::MAX_LINE);
    }

    #[test]
    fn a_release_needs_a_version_and_a_zip() {
        let link = format!("{API_DOWNLOADS}1.2/api.zip");
        let zip = serde_json::json!([{ "browser_download_url": "notes.txt" }, { "browser_download_url": link, "digest": format!("sha256:{}", "AB".repeat(32)) }]);
        let good = read_release(&serde_json::json!({ "tag_name": " 1.2 ", "assets": zip })).unwrap();
        assert_eq!((good.version.as_str(), good.url.as_str()), ("1.2", link.as_str()));
        // Use only the project's own releases and keep the hash from GitHub.
        assert!(read_release(
            &serde_json::json!({ "tag_name": "1.2", "assets": [{ "browser_download_url": "https://elsewhere.example/api.zip" }] })
        )
        .is_err());
        assert_eq!(good.sha256, Some("ab".repeat(32)));
        for digest in [None, Some("sha256:AB12")] {
            assert!(read_release(
                &serde_json::json!({ "tag_name": "1.2", "assets": [{ "browser_download_url": link, "digest": digest }] })
            )
            .is_err());
        }
        assert!(
            read_release(&serde_json::json!({ "tag_name": "1.2", "assets": [{ "browser_download_url": "http://x/api.zip" }] })).is_err()
        );
        assert!(read_release(&serde_json::json!({ "tag_name": "  ", "assets": zip })).is_err());
        assert!(read_release(&serde_json::json!({ "assets": zip })).is_err());
        assert!(read_release(&serde_json::json!({ "tag_name": "1.2", "assets": [] })).is_err());
        assert!(read_release(&serde_json::json!({ "tag_name": "1.2" })).is_err());
    }

    #[test]
    fn waits_read_in_whole_minutes() {
        assert_eq!(in_minutes(Duration::from_secs(45)), "1 minute");
        assert_eq!(in_minutes(Duration::from_secs(605)), "11 minutes");
    }

    #[test]
    fn clearing_downloads_only_touches_steam_data() {
        let folder = std::env::temp_dir().join(format!("hub-steamapps-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("steamapps").join("downloading")).unwrap();
        std::fs::create_dir_all(folder.join("ShooterGame")).unwrap();
        delete_temp_files(&folder).unwrap();
        delete_temp_files(&folder).unwrap();
        assert!(!folder.join("steamapps").exists());
        assert!(folder.join("ShooterGame").is_dir());
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn copy_folders(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
        let (cache, server) = (root.join("cache"), root.join("server"));
        std::fs::create_dir_all(cache.join("Engine")).unwrap();
        std::fs::create_dir_all(server.join("Engine")).unwrap();
        (root, cache, server)
    }

    #[test]
    fn an_empty_file_replaced_counts_and_keeps_the_mark() {
        let (root, depot, server) = copy_folders("mark-empty-file");
        // A folder sits where one file goes, so that one fails whatever happens.
        std::fs::write(depot.join("Engine").join("blocked"), "old").unwrap();
        std::fs::create_dir_all(server.join("Engine").join("blocked")).unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            copy_folder_with(&depot, &server, &[], |_| true, true, &cancel, |_| {})
                .unwrap()
                .len(),
            1
        );
        assert!(!needs_repair(&server), "not one file was replaced, so it is as it was");
        // An empty file adds no bytes, but replacing one still changes the install.
        std::fs::write(server.join("Engine").join("empty"), "newer build's contents").unwrap();
        std::fs::write(depot.join("Engine").join("empty"), "").unwrap();
        assert_eq!(
            copy_folder_with(&depot, &server, &[], |_| true, true, &cancel, |_| {})
                .unwrap()
                .len(),
            1
        );
        assert_eq!(std::fs::read(server.join("Engine").join("empty")).unwrap(), b"");
        assert!(needs_repair(&server));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn write_dated(path: &Path, text: &str, time: std::time::SystemTime) {
        std::fs::write(path, text).unwrap();
        std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    fn run_copy(cache: &Path, server: &Path, smart: bool) -> (usize, Stage) {
        let mut last = None;
        let failed = copy_update(cache, server, smart, &AtomicBool::new(false), |stage| last = Some(stage)).unwrap();
        (failed, last.unwrap())
    }

    #[test]
    fn space_reserves_replacements_even_after_larger_new_files() {
        let mut jobs: Vec<_> = (0..COPY_THREADS)
            .map(|_| CopyJob {
                from: PathBuf::new(),
                to: PathBuf::new(),
                size: 20,
                previous: 0,
            })
            .collect();
        jobs.push(CopyJob {
            from: PathBuf::new(),
            to: PathBuf::new(),
            size: 19,
            previous: 30,
        });
        assert_eq!(space_needed(&jobs), 20 * COPY_THREADS as u64 + 19);
    }

    #[test]
    #[ignore = "local disk timing comparison"]
    fn benchmark_smart_copy_scan() {
        let (root, cache, server) = copy_folders("scan-speed");
        let (from, to) = (cache.join("Engine"), server.join("Engine"));
        let stamp = std::time::SystemTime::now();
        for i in 0..2_000 {
            write_dated(&from.join(i.to_string()), "aaaa", stamp);
            write_dated(&to.join(i.to_string()), "aaaa", stamp);
        }
        let mut old = Vec::new();
        let mut new = Vec::new();
        for _ in 0..11 {
            let start = std::time::Instant::now();
            for entry in std::fs::read_dir(&from).unwrap() {
                let entry = entry.unwrap();
                let meta = std::fs::metadata(to.join(entry.file_name())).unwrap();
                assert!(!needs_copy(&entry.metadata().unwrap(), &meta));
            }
            old.push(start.elapsed());
            let start = std::time::Instant::now();
            let mut plan = Plan::default();
            plan_folder(&from, &to, &[], true, &AtomicBool::new(false), &mut plan).unwrap();
            assert!(plan.jobs.is_empty());
            new.push(start.elapsed());
        }
        old.sort();
        new.sort();
        println!(
            "Median over 11 scans of 2000 matching files, direct lookups {:?}, planner {:?}",
            old[5], new[5]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn smart_copy_only_replaces_changed_files() {
        let (root, cache, server) = copy_folders("smart");
        let (cached, game) = (cache.join("Engine"), server.join("Engine"));
        let time = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let hour = std::time::Duration::from_secs(3600);
        for name in ["same", "newer", "older", "size", "new"] {
            write_dated(&cached.join(name), "aaaa", time);
        }
        write_dated(&game.join("same"), "keep", time);
        write_dated(&game.join("newer"), "keep", time + hour);
        write_dated(&game.join("older"), "keep", time - hour);
        write_dated(&game.join("size"), "keep it", time);
        let read = |name: &str| std::fs::read_to_string(game.join(name)).unwrap();

        let (failed, last) = run_copy(&cache, &server, true);
        assert_eq!(failed, 0);
        assert_eq!(
            (read("same"), read("newer")),
            ("keep".to_string(), "keep".to_string()),
            "unchanged files are left alone"
        );
        assert_eq!(
            (read("older"), read("size"), read("new")),
            ("aaaa".to_string(), "aaaa".to_string(), "aaaa".to_string())
        );
        assert_eq!(
            (last.total, last.done, last.percent),
            (12, 12, Some(100.0)),
            "only real copies count towards progress"
        );

        let (_, last) = run_copy(&cache, &server, true);
        assert_eq!(
            (last.total, last.percent),
            (0, Some(100.0)),
            "copied files keep their date, so nothing is copied twice"
        );

        let (_, last) = run_copy(&cache, &server, false);
        assert_eq!(last.total, 20, "with smart copy off everything is copied");
        assert_eq!(read("same"), "aaaa");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copying_protects_saves_and_renews_steam_records() {
        let (root, cache, server) = copy_folders("saved");
        // Any case must match, because Windows treats these as the same folder.
        std::fs::create_dir_all(cache.join("SHOOTERGAME").join("SAVED")).unwrap();
        std::fs::create_dir_all(cache.join("steamapps")).unwrap();
        std::fs::create_dir_all(server.join("ShooterGame").join("Saved")).unwrap();
        std::fs::create_dir_all(server.join("steamapps")).unwrap();
        std::fs::write(cache.join("SHOOTERGAME").join("SAVED").join("x.ark"), "cache").unwrap();
        std::fs::write(cache.join("steamapps").join("new.acf"), "new").unwrap();
        std::fs::write(server.join("ShooterGame").join("Saved").join("x.ark"), "mine").unwrap();
        std::fs::write(server.join("steamapps").join("old.acf"), "old").unwrap();
        for smart in [true, false] {
            run_copy(&cache, &server, smart);
            assert_eq!(
                std::fs::read(server.join("ShooterGame").join("Saved").join("x.ark")).unwrap(),
                b"mine"
            );
            assert!(server.join("steamapps").join("new.acf").is_file());
            assert!(!server.join("steamapps").join("old.acf").exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_install_copy_keeps_the_old_build_record() {
        let (root, from, to) = copy_folders("install-records");
        std::fs::create_dir_all(from.join("steamapps")).unwrap();
        std::fs::create_dir_all(to.join("steamapps")).unwrap();
        std::fs::write(from.join("steamapps").join("build.acf"), "new").unwrap();
        std::fs::write(to.join("steamapps").join("build.acf"), "old").unwrap();
        std::fs::write(from.join("Engine").join("blocked"), "aaa").unwrap();
        std::fs::create_dir_all(to.join("Engine").join("blocked")).unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(copy_folder(&from, &to, &[], &cancel, |_| {}).unwrap(), 1);
        assert_eq!(std::fs::read(to.join("steamapps").join("build.acf")).unwrap(), b"old");
        std::fs::remove_dir_all(to.join("Engine").join("blocked")).unwrap();
        assert_eq!(copy_folder(&from, &to, &[], &cancel, |_| {}).unwrap(), 0);
        assert_eq!(std::fs::read(to.join("steamapps").join("build.acf")).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_install_can_be_copied_without_its_saves() {
        let (root, from, to) = copy_folders("install");
        let saves = from.join("ShooterGame").join("Saved").join("SavedArks");
        std::fs::create_dir_all(&saves).unwrap();
        std::fs::write(saves.join("World.ark"), "world").unwrap();
        std::fs::write(from.join("Engine").join("game.dll"), "new").unwrap();
        std::fs::write(to.join("Engine").join("game.dll"), "old").unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(copy_folder(&from, &to, &save_folders(&from), &cancel, |_| {}).unwrap(), 0);
        assert_eq!(std::fs::read(to.join("Engine").join("game.dll")).unwrap(), b"new");
        assert!(!to.join("ShooterGame").exists(), "saves were left out");
        assert_eq!(copy_folder(&from, &to, &[], &cancel, |_| {}).unwrap(), 0);
        assert!(to.join("ShooterGame").join("Saved").join("SavedArks").join("World.ark").is_file());
        cancel.store(true, Ordering::Relaxed);
        assert!(copy_folder(&from, &to, &[], &cancel, |_| {}).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_junction_is_refused_by_name_before_anything_is_copied() {
        let (root, from, to) = copy_folders("junction");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("theirs.txt"), "theirs").unwrap();
        std::fs::write(from.join("Engine").join("game.dll"), "new").unwrap();
        let link = from.join("Plugins");
        if crate::paths::junction(&link, &outside) {
            let cancel = AtomicBool::new(false);
            let error = copy_folder(&from, &to, &[], &cancel, |_| {}).unwrap_err().to_string();
            assert!(error.contains(&link.display().to_string()), "{error}");
            assert!(!to.join("Engine").join("game.dll").exists(), "before anything is copied");
            // One that is left out of the copy anyway is no bar.
            assert_eq!(copy_folder(&from, &to, std::slice::from_ref(&link), &cancel, |_| {}).unwrap(), 0);
            // In the shared download it still counts as a file that couldn't be copied, so Steam repairs the server.
            let (failed, _) = run_copy(&from, &to, true);
            assert_eq!(failed, 1);
            assert!(!to.join("Plugins").exists(), "it is never followed");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_would_not_copy_is_named_with_why() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, from, to) = copy_folders("named");
        let held = from.join("Engine").join("held.dll");
        std::fs::write(&held, "x").unwrap();
        let open = std::fs::OpenOptions::new().read(true).share_mode(0).open(&held).unwrap();
        let failed = copy_install(&from, &to, &[], &AtomicBool::new(false), |_| {}).unwrap();
        drop(open);
        assert!(
            failed.len() == 1 && failed[0].contains(&held.display().to_string()) && failed[0].contains("os error 32"),
            "{failed:?}"
        );
        assert!(not_copied(&failed).starts_with("1 files could not be copied, ") && not_copied(&failed).contains("held.dll"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_that_would_not_fit_is_refused() {
        let dir = std::env::temp_dir();
        let error = check_room(&dir, u64::MAX).unwrap_err().to_string();
        assert!(error.contains("enough free space"), "{error}");
        assert!(check_room(&dir, 0).is_ok());
        // Through the copy itself: a sparse file bigger than any drive here.
        let (root, from, to) = copy_folders("no-room");
        let big = std::fs::File::create(from.join("Engine").join("big.pak")).unwrap();
        drop(big);
        let marked = std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(from.join("Engine").join("big.pak"))
            .output();
        if marked.is_ok_and(|out| out.status.success())
            && std::fs::File::options()
                .write(true)
                .open(from.join("Engine").join("big.pak"))
                .unwrap()
                .set_len(8 << 40)
                .is_ok()
        {
            std::fs::write(from.join("Engine").join("small.dll"), "x").unwrap();
            let error = copy_install(&from, &to, &[], &AtomicBool::new(false), |_| {})
                .unwrap_err()
                .to_string();
            assert!(error.contains("enough free space"), "{error}");
            assert!(!to.join("Engine").join("small.dll").exists(), "before anything is copied");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_copy_brings_empty_folders_too() {
        let (root, from, to) = copy_folders("empty-folders");
        std::fs::create_dir_all(from.join("Plugins").join("Output")).unwrap();
        std::fs::write(from.join("Engine").join("game.dll"), "new").unwrap();
        assert_eq!(copy_folder(&from, &to, &[], &AtomicBool::new(false), |_| {}).unwrap(), 0);
        assert!(to.join("Plugins").join("Output").is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A rollback puts an older build over a newer one, whose own files would stay and still be loaded.
    #[test]
    fn a_rollback_takes_out_the_files_only_the_newer_build_had() {
        let root = crate::paths::TestDir::new("rollback-dropped");
        let (depot, server) = (root.join("depot"), root.join("server"));
        let pak = |name: &str| format!("ShooterGame/Content/Paks/{name}.pak");
        listed_install(&depot, &[&pak("a")]);
        listed_install(&server, &[&pak("a"), &pak("new"), "ShooterGame/Binaries/Win64/api.dll"]);
        for name in [
            "ShooterGame/Content/Paks/new.ucas",
            "ShooterGame/Content/Paks/mine.pak",
            "ShooterGame/Saved/world.ark",
        ] {
            let path = server.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "kept").unwrap();
        }
        let copy = |cancel: bool| copy_folder_with(&depot, &server, &[], |_| true, true, &AtomicBool::new(cancel), |_| {});
        // A file that can't be replaced: nothing goes, and the newer build's lists stay for the next try.
        let blocked = depot.join("Engine/blocked");
        std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, "file").unwrap();
        std::fs::create_dir_all(server.join("Engine/blocked/folder")).unwrap();
        assert_eq!(copy(false).unwrap().len(), 1);
        assert!(server.join(pak("new")).is_file());
        std::fs::remove_dir_all(server.join("Engine/blocked")).unwrap();
        assert!(copy(true).is_err());
        assert!(server.join(pak("new")).is_file(), "a cancelled rollback removes nothing");

        assert!(copy(false).unwrap().is_empty());
        assert!(!server.join(pak("new")).exists() && !server.join("ShooterGame/Content/Paks/new.ucas").exists());
        for name in [
            "ShooterGame/Content/Paks/a.pak",
            "ShooterGame/Content/Paks/mine.pak",
            "ShooterGame/Saved/world.ark",
            "ShooterGame/Binaries/Win64/api.dll",
        ] {
            assert!(server.join(name).is_file(), "{name}");
        }
        let list = |root: &Path| std::fs::read_to_string(root.join(BUILD_LISTS[1])).unwrap();
        assert_eq!(list(&server), list(&depot));
    }

    #[cfg(windows)]
    #[test]
    fn an_update_takes_out_the_files_the_new_build_dropped() {
        let (root, cache, server) = copy_folders("dropped");
        let paks = |root: &Path| root.join("ShooterGame").join("Content").join("Paks");
        for root in [&cache, &server] {
            std::fs::create_dir_all(paks(root)).unwrap();
            std::fs::write(paks(root).join("a.pak"), "a").unwrap();
        }
        let list = |names: &[&str]| {
            names
                .iter()
                .map(|name| format!("{name}\t2026-11-14T20:13:39.875Z\r\n"))
                .collect::<String>()
        };
        // The game's lists name the .pak only; its two companions go with it.
        for name in ["b.pak", "b.ucas", "b.utoc", "mine.pak"] {
            std::fs::write(paks(&server).join(name), "old").unwrap();
        }
        let saved = server.join("ShooterGame").join("Saved");
        std::fs::create_dir_all(&saved).unwrap();
        std::fs::write(saved.join("x.ark"), "world").unwrap();
        std::fs::write(root.join("outside.dll"), "outside").unwrap();
        std::fs::write(server.join("Engine").join("gone.dll"), "old").unwrap();
        std::fs::write(server.join("Engine").join("unlisted.dll"), "plugin").unwrap();
        std::fs::write(cache.join("Engine").join("kept.dll"), "kept").unwrap();
        std::fs::write(
            server.join("Manifest_UFSFiles_Win64.txt"),
            list(&[
                "ShooterGame/Content/Paks/a.pak",
                "ShooterGame/Content/Paks/b.pak",
                "ShooterGame/Saved/x.ark",
                "../outside.dll",
            ]),
        )
        .unwrap();
        std::fs::write(
            server.join("Manifest_NonUFSFiles_Win64.txt"),
            list(&["Engine/gone.dll", "Engine/kept.dll", "ShooterGame/Binaries/Win64/api.dll"]),
        )
        .unwrap();
        // A plugin or the Server API can write its own file where the game once had one.
        let api = server.join("ShooterGame").join("Binaries").join("Win64").join("api.dll");
        std::fs::create_dir_all(api.parent().unwrap()).unwrap();
        std::fs::write(&api, "the api's own").unwrap();
        std::fs::write(cache.join("Manifest_UFSFiles_Win64.txt"), list(&["ShooterGame/Content/Paks/a.pak"])).unwrap();
        std::fs::write(cache.join("Manifest_NonUFSFiles_Win64.txt"), "").unwrap();
        std::fs::write(cache.join("Engine").join("blocked"), "new").unwrap();
        std::fs::create_dir_all(server.join("Engine").join("blocked")).unwrap();
        assert_eq!(run_copy(&cache, &server, true).0, 1);
        assert!(
            paks(&server).join("b.pak").is_file(),
            "not while a file of the new build is missing"
        );
        std::fs::remove_dir_all(server.join("Engine").join("blocked")).unwrap();
        // The lists of the old build are still the server's, so the next copy can tell.
        assert_eq!(run_copy(&cache, &server, true).0, 0);
        for name in ["b.pak", "b.ucas", "b.utoc"] {
            assert!(!paks(&server).join(name).exists(), "{name}");
        }
        assert!(!server.join("Engine").join("gone.dll").exists());
        assert!(api.is_file());
        assert!(paks(&server).join("a.pak").is_file() && paks(&server).join("mine.pak").is_file());
        assert!(
            server.join("Engine").join("kept.dll").is_file(),
            "the new build has it, whatever its list says"
        );
        assert!(
            server.join("Engine").join("unlisted.dll").is_file() && saved.join("x.ark").is_file() && root.join("outside.dll").is_file()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn steam_files_are_always_renewed() {
        let (root, cache, server) = copy_folders("steamfiles");
        let time = std::time::SystemTime::now();
        write_dated(&cache.join("steamclient64.dll"), "aaaa", time);
        write_dated(&server.join("steamclient64.dll"), "keep", time);
        run_copy(&cache, &server, true);
        assert_eq!(std::fs::read(server.join("steamclient64.dll")).unwrap(), b"aaaa");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_finished_download_counts_as_complete() {
        let (root, cache, _) = copy_folders("manifest");
        assert!(!download_complete(&cache), "no record means no finished download");
        std::fs::create_dir_all(cache.join("steamapps")).unwrap();
        let manifest = cache.join("steamapps").join(format!("appmanifest_{APP_ID}.acf"));
        let record = |flags: &str, target: &str| {
            format!(
                "\"AppState\"\n{{\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"buildid\"\t\t\"100\"\n\t\"TargetBuildID\"\t\t\"{target}\"\n}}\n"
            )
        };
        std::fs::write(&manifest, record("4", "100")).unwrap();
        assert!(download_complete(&cache));
        assert_eq!(installed_build(&cache).as_deref(), Some("100"));
        std::fs::write(&manifest, record("1026", "100")).unwrap();
        assert!(!download_complete(&cache), "Steam is still working on it");
        std::fs::write(&manifest, record("4", "200")).unwrap();
        assert!(!download_complete(&cache), "a newer build was still on its way");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn big_files_go_first_and_steam_records_last() {
        let (root, cache, server) = copy_folders("order");
        std::fs::create_dir_all(cache.join("steamapps")).unwrap();
        std::fs::write(cache.join("steamapps").join("build.acf"), "a long steam record").unwrap();
        std::fs::write(cache.join("Engine").join("small"), "a").unwrap();
        std::fs::write(cache.join("Engine").join("big"), "aaa").unwrap();
        let (game, steam) = plan_copy(&cache, &server, &server.join("staged"), true, &AtomicBool::new(false)).unwrap();
        let names = |jobs: &[CopyJob]| {
            jobs.iter()
                .map(|job| job.to.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&game.jobs), ["big", "small"]);
        assert_eq!(names(&steam.jobs), ["build.acf"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_file_is_counted_and_leaves_nothing_behind() {
        let (root, cache, server) = copy_folders("fail");
        std::fs::write(cache.join("Engine").join("blocked"), "aaa").unwrap();
        std::fs::write(cache.join("Engine").join("fine"), "aaa").unwrap();
        std::fs::create_dir_all(server.join("Engine").join("blocked")).unwrap();
        let (failed, _) = run_copy(&cache, &server, true);
        assert_eq!(failed, 1);
        assert!(server.join("Engine").join("fine").is_file(), "one bad file must not stop the rest");
        assert!(!server.join("Engine").join("blocked.part").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unfinished_copy_keeps_the_old_steam_records() {
        let (root, cache, server) = copy_folders("records");
        std::fs::create_dir_all(cache.join("steamapps")).unwrap();
        std::fs::create_dir_all(server.join("steamapps")).unwrap();
        std::fs::write(cache.join("steamapps").join("build.acf"), "new").unwrap();
        std::fs::write(server.join("steamapps").join("build.acf"), "old").unwrap();
        std::fs::write(cache.join("Engine").join("blocked"), "aaa").unwrap();
        std::fs::create_dir_all(server.join("Engine").join("blocked")).unwrap();
        let record = server.join("steamapps").join("build.acf");

        assert!(copy_update(&cache, &server, true, &AtomicBool::new(true), |_| {}).is_err());
        assert_eq!(
            std::fs::read(&record).unwrap(),
            b"old",
            "a cancelled copy must not change the build"
        );
        assert_eq!(run_copy(&cache, &server, true).0, 1);
        assert_eq!(
            std::fs::read(&record).unwrap(),
            b"old",
            "a failed copy must not claim the new build"
        );

        std::fs::remove_dir_all(server.join("Engine").join("blocked")).unwrap();
        assert_eq!(run_copy(&cache, &server, true).0, 0);
        assert_eq!(std::fs::read(&record).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_steam_record_copy_leaves_the_old_set_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, cache, server) = copy_folders("record-swap");
        let (new, old) = (cache.join("steamapps"), server.join("steamapps"));
        std::fs::create_dir_all(&new).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(new.join("a.acf"), "new").unwrap();
        std::fs::write(new.join("b.acf"), "new").unwrap();
        std::fs::write(old.join("a.acf"), "old").unwrap();
        std::fs::write(old.join("gone.acf"), "old").unwrap();
        // Held with no sharing, so only the last phase, copying Steam's records, fails.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(new.join("b.acf"))
            .unwrap();
        let cancel = AtomicBool::new(false);
        let old_set_whole = || std::fs::read(old.join("a.acf")).unwrap() == b"old" && old.join("gone.acf").is_file();
        assert_eq!(copy_update(&cache, &server, true, &cancel, |_| {}).unwrap(), 1);
        assert!(old_set_whole(), "an update copy");
        assert_eq!(copy_folder(&cache, &server, &[], &cancel, |_| {}).unwrap(), 1);
        assert!(old_set_whole(), "an install copy");
        drop(held);
        assert_eq!(run_copy(&cache, &server, true).0, 0);
        assert_eq!(std::fs::read(old.join("a.acf")).unwrap(), b"new");
        assert!(
            old.join("b.acf").is_file() && !old.join("gone.acf").exists(),
            "the new set, whole and alone"
        );
        // The repair mark is the caller's to end, once it knows the whole build is in place.
        assert!(needs_repair(&server));
        clear_repair(&server).unwrap();
        assert_eq!(std::fs::read_dir(&server).unwrap().count(), 2, "nothing left over beside it");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_swap_cut_off_between_its_renames_still_shows_the_new_records_and_is_put_right() {
        let (root, cache, server) = copy_folders("cut-swap");
        let swap = server.join("steamapps.hub-swap-0123456789abcdef");
        let record = |build: &str| format!("\"AppState\"\n{{\n\t\"buildid\"\t\t\"{build}\"\n}}\n");
        let manifest = format!("appmanifest_{APP_ID}.acf");
        for (set, build) in [("new", "7"), ("old", "6")] {
            std::fs::create_dir_all(swap.join(set)).unwrap();
            std::fs::write(swap.join(set).join(&manifest), record(build)).unwrap();
        }
        assert_eq!(
            installed_build(&server).as_deref(),
            Some("7"),
            "read where the cut-off swap left it"
        );
        std::fs::create_dir_all(cache.join("steamapps")).unwrap();
        std::fs::write(cache.join("steamapps").join(&manifest), record("8")).unwrap();
        assert_eq!(run_copy(&cache, &server, true).0, 0);
        assert_eq!(installed_build(&server).as_deref(), Some("8"));
        assert!(!swap.exists(), "the next copy clears what the cut-off swap left");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folders_of_the_users_named_like_the_swap_ones_are_never_removed() {
        let (root, cache, server) = copy_folders("own-folders");
        std::fs::create_dir_all(cache.join("steamapps")).unwrap();
        std::fs::write(cache.join("steamapps").join("new.acf"), "new").unwrap();
        for name in ["steamapps.old", "steamapps.new"] {
            std::fs::create_dir_all(server.join(name)).unwrap();
            std::fs::write(server.join(name).join("keep.txt"), "mine").unwrap();
            std::fs::create_dir_all(cache.join(name)).unwrap();
            std::fs::write(cache.join(name).join("theirs.txt"), "copied").unwrap();
        }
        let cancel = AtomicBool::new(false);
        assert_eq!(copy_update(&cache, &server, true, &cancel, |_| {}).unwrap(), 0);
        assert_eq!(copy_folder(&cache, &server, &[], &cancel, |_| {}).unwrap(), 0);
        for name in ["steamapps.old", "steamapps.new"] {
            assert!(
                server.join(name).join("keep.txt").is_file() && server.join(name).join("theirs.txt").is_file(),
                "{name}"
            );
        }
        assert!(server.join("steamapps").join("new.acf").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cancelled_copy_stops_and_says_so() {
        let (root, cache, server) = copy_folders("cancel");
        std::fs::write(cache.join("Engine").join("a"), "aaa").unwrap();
        assert!(copy_update(&cache, &server, true, &AtomicBool::new(true), |_| {}).is_err());
        assert!(!server.join("Engine").join("a").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_each_install_stage() {
        let line = " Update state (0x61) downloading, progress: 42.17 (5000 / 12000)";
        assert_eq!(
            stage_in(line),
            Some(Stage {
                phase: "Downloading",
                percent: Some(42.17),
                done: 5000,
                total: 12000
            })
        );
        let check = stage_in(" Update state (0x81) verifying update, progress: 4.76 (58 / 122)").unwrap();
        assert_eq!(check.phase, "Checking files");
        assert_eq!(
            stage_in(" Update state (0x101) committing, progress: 10.00 (1 / 10)")
                .unwrap()
                .phase,
            "Installing files"
        );
        assert_eq!(stage_in(" Update state (0x0) unknown, progress: 0.00 (0 / 0)"), None);
        assert_eq!(
            stage_in(" Update state (0x61) downloading, progress: 120.00 (6 / 5)")
                .unwrap()
                .percent,
            Some(100.0)
        );
        assert_eq!(stage_in("[ 25%] Downloading update (1 of 4 KB)...").unwrap().percent, Some(25.0));
        assert_eq!(
            stage_in("Logging in user 'anonymous' to Steam Public...").unwrap().phase,
            "Connecting to Steam"
        );
        assert_eq!(stage_in("Success! App '2430930' fully installed."), None);
    }

    #[test]
    fn rebuilds_lines_from_console_codes() {
        let mut terminal = Terminal::default();
        let bytes = b"\x1b[?25l\x1b[2J\x1b]0;steamcmd\x07\x1b[1;1HFirst\x1b[K\r\nSec\x1b[1Cond\x1b[K\x1b[3;1HThi";
        assert_eq!(terminal.feed(bytes), ["First", "Sec ond"]);
        assert_eq!(terminal.feed(b"rd\r\n"), ["Third"]);
    }

    #[test]
    fn a_path_in_the_console_title_is_not_glued_onto_the_next_line() {
        let mut terminal = Terminal::default();
        assert_eq!(
            terminal.feed(b"\x1b]0;C:\\Tools\\steamcmd.exe\x07Logging directory\r\n"),
            ["Logging directory"]
        );
        assert_eq!(terminal.feed(b"\x1b]0;C:\\a b.exe\x1b\\Next\r\n"), ["Next"], "the other ending");
        assert!(terminal.feed(b"\x1b]0;C:\\a\x1b").is_empty(), "cut off inside its ending");
        assert_eq!(terminal.feed(b"\\Third\r\n"), ["Third"]);
        assert_eq!(
            terminal.feed(b"\x1b]0;never ended\r\nError! App\r\n"),
            ["Error! App"],
            "a title with no ending can't swallow what follows"
        );
    }

    /// A stand-in SteamCMD that runs `lines`, and a folder for it to install to.
    fn fake(name: &str, lines: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (steamcmd, folder) = (root.join("tools").join("steamcmd.bat"), root.join("server"));
        std::fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&steamcmd, format!("@echo off\r\n{lines}")).unwrap();
        (root, steamcmd, folder)
    }

    #[cfg(windows)]
    #[test]
    fn the_last_failed_try_is_reported_without_another_wait() {
        let (root, steamcmd, folder) = fake(
            "last-try",
            "echo Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n",
        );
        let began = Instant::now();
        let mut ended = began;
        let error = update(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| ended = Instant::now()).unwrap_err();
        assert!(error.to_string().contains("0x6"), "{error}");
        // Counted from its last line, as the turn of another SteamCMD test can come first.
        assert!(ended.elapsed() < Duration::from_secs(4), "{:?}", ended.elapsed());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    const IMPATIENT: Patience = Patience {
        still: Duration::from_secs(3),
        slow: Duration::from_secs(600),
        repeating: Duration::from_secs(600),
        between: Duration::from_millis(50),
    };

    #[cfg(windows)]
    #[test]
    fn a_run_that_gets_nowhere_is_ended_and_the_next_gets_its_turn() {
        // It prints one line over and over, as a stuck SteamCMD does.
        let (root, steamcmd, folder) = fake("stuck", "for /l %%i in (1,1,60) do (echo  Update state ^(0x61^) downloading, progress: 99.32 ^(1 / 2^)& ping -n 2 127.0.0.1 >nul)\r\necho Success! App '2430930' fully installed.\r\n");
        let mut lines = Vec::new();
        let result = update_with(&steamcmd, &folder, false, 5, &AtomicBool::new(false), &IMPATIENT, |line| {
            lines.push(line)
        });
        // Bounded by what the code decides, not by how long a loaded machine takes: the script prints 60 lines a run
        // and is ended by the code after 3 seconds of the same one, so a run left to go on shows all of them.
        let shown = lines.iter().filter(|line| line.contains("Update state")).count();
        assert!(shown < 60, "the stuck runs were not ended, they printed {shown} lines: {lines:?}");
        let error = result.unwrap_err();
        assert!(error.to_string().contains("3 seconds"), "says why: {error}");
        assert_eq!(
            error.kind(),
            io::ErrorKind::TimedOut,
            "so it doesn't count against the shared download"
        );
        assert_eq!(
            lines.iter().filter(|line| line.contains("so it was ended")).count(),
            2,
            "two stuck runs are enough: {lines:?}"
        );
        drop(steamcmd_turn(&steamcmd, &AtomicBool::new(true), &mut |_| {}).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_slow_download_and_a_silent_busy_one_are_left_to_work() {
        let began = Instant::now();
        let mut progress = Progress::new(&PATIENCE, began);
        let minute = |n: u64| began + Duration::from_secs(60 * n);
        // One more megabyte every 14 minutes, all day.
        for n in 1..100 {
            assert!(!progress.stuck(0, minute(14 * n) - Duration::from_secs(1)));
            progress.line(
                &format!(" Update state (0x61) downloading, progress: 1.00 ({n} / 12316675055)"),
                minute(14 * n),
            );
        }
        let quiet = 14 * 99;
        // Silent, or printing what it printed before, but using the drive.
        for n in 1..6 {
            progress.line(
                " Update state (0x61) downloading, progress: 1.00 (7 / 12316675055)",
                minute(quiet + 10 * n),
            );
            assert!(!progress.stuck(WORKING * n, minute(quiet + 10 * n)));
        }
        assert!(!progress.stuck(WORKING * 5 + 4096, minute(quiet + 59)));
        for n in 6..9 {
            assert!(!progress.stuck(WORKING * n, minute(quiet + 10 * n)), "{n}");
        }
        assert!(
            progress.stuck(WORKING * 9, minute(quiet + 90)),
            "90 minutes with nothing new is a run going round in circles"
        );
        // A depot download prints nothing until it is done, so only the drive says it is working.
        let mut depot = Progress::new(&DEPOT_PATIENCE, began);
        for n in 1..300 {
            assert!(!depot.stuck(WORKING * n, minute(10 * n)), "{n}");
        }
        assert!(depot.stuck(WORKING * 299, minute(2990 + 15)));
        let mut silent = Progress::new(&PATIENCE, began);
        assert!(!silent.stuck(WORKING - 1, minute(15) - Duration::from_secs(1)));
        assert!(silent.stuck(WORKING - 1, minute(15)), "a stuck run's own logs aren't work");
    }

    #[cfg(windows)]
    #[test]
    fn a_run_going_round_in_circles_is_reported_while_it_runs_and_not_tried_again() {
        let (root, steamcmd, folder) = fake("circles", "for /l %%i in (1,1,20) do (echo  Update state ^(0x61^) downloading, progress: 99.32 ^(1 / 2^)& ping -n 2 127.0.0.1 >nul)\r\necho Success! App '2430930' fully installed.\r\n");
        let circling = Patience {
            still: Duration::from_secs(600),
            slow: Duration::from_secs(2),
            repeating: Duration::from_secs(5),
            ..IMPATIENT
        };
        let mut lines = Vec::new();
        let error = update_with(&steamcmd, &folder, false, 5, &AtomicBool::new(false), &circling, |line| {
            lines.push(line)
        })
        .unwrap_err();
        assert!(hung(&error) && error.to_string().contains("5 seconds"), "{error}");
        assert_eq!(
            lines.iter().filter(|line| line.contains("so it was ended")).count(),
            1,
            "not tried again: {lines:?}"
        );
        let (slow, ended) = (
            lines.iter().position(|line| line == SLOW),
            lines.iter().position(|line| line.contains("so it was ended")),
        );
        assert!(slow.is_some() && slow < ended, "said while it ran: {lines:?}");
        assert_eq!(lines.iter().filter(|line| *line == SLOW).count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_ending_with_no_line_break_is_seen_before_what_was_left_behind_goes() {
        let (root, steamcmd, folder) = fake("no-break", "echo Loading Steam API...OK\r\nstart /b cmd /c \"ping -n 40 127.0.0.1 >nul\"\r\n<nul set /p =Success! App '2430930' fully installed.\r\nexit /b 0\r\n");
        let patient = Patience {
            still: Duration::from_secs(25),
            ..IMPATIENT
        };
        let mut began = None;
        update_with(&steamcmd, &folder, false, 1, &AtomicBool::new(false), &patient, |line| {
            if line.starts_with("Loading") {
                began = Some(Instant::now())
            }
        })
        .unwrap();
        assert!(began.unwrap().elapsed() < Duration::from_secs(20), "{:?}", began.unwrap().elapsed());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_steamcmd_that_replaces_itself_is_waited_for() {
        let (root, steamcmd, folder) = fake(
            "replaced",
            "echo Update complete, launching...\r\nstart /b cmd /c \"%~dp0next.bat\"\r\nexit /b 0\r\n",
        );
        std::fs::write(
            root.join("tools").join("next.bat"),
            "@echo off\r\nping -n 3 127.0.0.1 >nul\r\necho Success! App '2430930' fully installed.\r\n",
        )
        .unwrap();
        assert!(update(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| {}).is_ok());
        // It writes its records after saying it finished.
        std::fs::write(
            root.join("tools").join("next.bat"),
            "@echo off\r\necho Success! App '2430930' fully installed.\r\nping -n 4 127.0.0.1 >nul\r\necho x>\"%~dp0records\"\r\n",
        )
        .unwrap();
        assert!(update(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| {}).is_ok());
        assert!(
            root.join("tools").join("records").is_file(),
            "ended before its records were written"
        );
        // One that leaves something behind after saying it finished isn't waited for.
        std::fs::write(
            &steamcmd,
            "@echo off\r\nstart /b cmd /c \"ping -n 60 127.0.0.1 >nul\"\r\necho Success! App '2430930' fully installed.\r\nexit /b 0\r\n",
        )
        .unwrap();
        let mut ended = None;
        update(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| {
            ended = Some(Instant::now())
        })
        .unwrap();
        assert!(ended.unwrap().elapsed() < Duration::from_secs(20));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_update_that_fails_twice_then_works_is_an_update_and_cancel_ends_the_wait_between() {
        let count = "if exist \"%~dp0second\" (echo Success! App '2430930' fully installed.& exit /b 0)\r\nif exist \"%~dp0first\" echo x>\"%~dp0second\"\r\necho x>\"%~dp0first\"\r\necho Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n";
        let (root, steamcmd, folder) = fake("third-time", count);
        let mut lines = Vec::new();
        update_with(&steamcmd, &folder, false, 5, &AtomicBool::new(false), &IMPATIENT, |line| {
            lines.push(line)
        })
        .unwrap();
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("SteamCMD attempt")).count(),
            2,
            "{lines:?}"
        );
        std::fs::remove_file(root.join("tools").join("second")).unwrap();
        let cancel = AtomicBool::new(false);
        let slow = Patience {
            between: Duration::from_secs(600),
            ..IMPATIENT
        };
        // Cancelled once the first try has failed, so inside the wait.
        let error = update_with(&steamcmd, &folder, false, 5, &cancel, &slow, |line| {
            if line.starts_with("SteamCMD attempt") {
                cancel.store(true, Ordering::Relaxed)
            }
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "cancelled");
        std::fs::remove_dir_all(root).unwrap();
    }

    const LOGIN: &str = "echo Connecting anonymously to Steam Public...OK\r\n";
    const PAST_LOGIN: &str = "echo Waiting for user info...OK\r\n";
    const FAILS: &str = "echo Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n";

    /// An install of the server program and `names`, with the game's own lists of them.
    fn listed_install(folder: &Path, names: &[&str]) {
        let names: Vec<&str> = names.iter().copied().chain([SERVER_PROGRAM]).collect();
        for name in &names {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "old").unwrap();
        }
        let list = |pak: bool| {
            names
                .iter()
                .filter(|name| name.ends_with(".pak") == pak)
                .map(|name| format!("{name}\t2026-11-14T20:13:39.875Z\r\n"))
                .collect::<String>()
        };
        std::fs::write(folder.join(BUILD_LISTS[0]), list(false)).unwrap();
        std::fs::write(folder.join(BUILD_LISTS[1]), list(true)).unwrap();
    }

    /// One failing run of `lines`: whether it touched the game, and whether it left the mark.
    fn failing_run(steamcmd: &Path, folder: &Path, lines: &str) -> (bool, bool) {
        std::fs::write(steamcmd, format!("@echo off\r\n{lines}{FAILS}")).unwrap();
        let (result, touched) = update_marked(steamcmd, folder, false, 1, &AtomicBool::new(false), |_| {});
        assert!(result.is_err());
        let marked = needs_repair(folder);
        clear_repair(folder).unwrap();
        (touched, marked)
    }

    #[cfg(windows)]
    #[test]
    fn what_other_programs_write_in_the_install_is_not_steamcmds_doing() {
        let (root, steamcmd, folder) = fake("eng201-others", "");
        listed_install(&folder, &["game.dll", "ShooterGame/Content/Paks/a.pak"]);
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        for theirs in ["nested\\world.ark", "steamcmd.log", "ShooterGame\\Binaries\\Win64\\plugin.db"] {
            assert_eq!(
                failing_run(
                    &steamcmd,
                    &folder,
                    &format!("{PAST_LOGIN}echo x>>\"%~dp0..\\server\\{theirs}\"\r\n")
                ),
                (false, false),
                "{theirs}"
            );
        }
        // A file of the game's, a .pak's companion, a .pak the new build adds, one of Steam's, and a file taken away.
        for (game, does) in [
            ("game.dll", "echo x>>"),
            ("ShooterGame\\Content\\Paks\\a.ucas", "echo x>>"),
            ("ShooterGame\\Content\\Paks\\new.pak", "echo x>>"),
            ("tier0_s64.dll", "echo x>>"),
            ("game.dll", "del "),
        ] {
            assert_eq!(
                failing_run(&steamcmd, &folder, &format!("{does}\"%~dp0..\\server\\{game}\"\r\n")),
                (true, true),
                "{game}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn odd_lines_in_the_games_lists_are_passed_over() {
        let (root, steamcmd, folder) = fake("eng201-odd", "");
        listed_install(&folder, &["game.dll"]);
        let outside = root.join("outside.dll");
        std::fs::write(&outside, "x").unwrap();
        let mut list = std::fs::read(folder.join(BUILD_LISTS[0])).unwrap();
        // Another case is the same file, and one missing before and after is no touch.
        list.extend(format!("\r\n\t\r\n../outside.dll\tx\r\n{}\tx\r\nbad|name?.dll\r\nnul\0l.dll\r\nShooterGame/Saved/world.ark\r\nGAME.DLL\r\ngone.dll\r\nShooterGame\r\n", outside.display()).bytes());
        list.extend([0xff, 0xfe, b'\r', b'\n']);
        list.extend("x".repeat(40_000).bytes());
        std::fs::write(folder.join(BUILD_LISTS[0]), &list).unwrap();
        std::fs::create_dir_all(folder.join("ShooterGame").join("Saved")).unwrap();
        assert_eq!(
            failing_run(
                &steamcmd,
                &folder,
                &format!("{PAST_LOGIN}echo x>>\"%~dp0..\\outside.dll\"\r\necho x>>\"%~dp0..\\server\\ShooterGame\\Saved\\world.ark\"\r\n")
            ),
            (false, false)
        );
        assert_eq!(
            failing_run(&steamcmd, &folder, "echo x>>\"%~dp0..\\server\\game.dll\"\r\n"),
            (true, true),
            "the good lines still count"
        );
        // One too long to be the game's is no list at all.
        let file = std::fs::OpenOptions::new().write(true).open(folder.join(BUILD_LISTS[1])).unwrap();
        file.set_len(LIST_MOST + 1).unwrap();
        drop(file);
        assert_eq!(failing_run(&steamcmd, &folder, LOGIN), (false, false));
        assert_eq!(failing_run(&steamcmd, &folder, PAST_LOGIN), (true, true));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_changes_while_a_run_waits_its_turn_is_not_steamcmds_doing() {
        let (root, steamcmd, folder) = fake("eng201-turn", "");
        listed_install(&folder, &["game.dll"]);
        std::fs::write(&steamcmd, format!("@echo off\r\n{LOGIN}{FAILS}")).unwrap();
        let held = crate::engine::lock(turn_of(&steamcmd));
        let (told, waits) = mpsc::channel();
        let run = std::thread::spawn({
            let (steamcmd, folder) = (steamcmd.clone(), folder.clone());
            move || {
                update_marked(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |line| {
                    if line.contains("Waiting for another") {
                        let _ = told.send(());
                    }
                })
                .1
            }
        });
        waits.recv().unwrap();
        std::fs::write(folder.join("game.dll"), "put there by the operator").unwrap();
        drop(held);
        assert!(!run.join().unwrap());
        assert!(!needs_repair(&folder));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_that_cant_be_read_marks_only_a_run_that_got_past_the_login() {
        let (root, steamcmd, folder) = fake("eng201-unreadable", "");
        listed_install(&folder, &["game.dll", "ShooterGame/Content/Paks/a.pak"]);
        let user = std::env::var("USERNAME").unwrap_or_default();
        let mine = folder.join("mine");
        let paks = folder.join("ShooterGame").join("Content").join("Paks");
        std::fs::create_dir_all(&mine).unwrap();
        for (locked, past_login) in [(&mine, false), (&paks, true)] {
            let deny = std::process::Command::new("icacls")
                .arg(locked)
                .args(["/deny", &format!("{user}:(F)")])
                .output();
            let seen = (deny.is_ok_and(|out| out.status.success()) && std::fs::read_dir(locked).is_err())
                .then(|| [LOGIN, PAST_LOGIN].map(|lines| failing_run(&steamcmd, &folder, lines)));
            let _ = std::process::Command::new("icacls").arg(locked).args(["/remove:d", &user]).output();
            match seen {
                Some(seen) => assert_eq!(seen, [(false, false), (past_login, past_login)], "{}", locked.display()),
                None => eprintln!("skipped: couldn't make a folder that can't be read"),
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_game_file_behind_a_junction_counts() {
        let (root, steamcmd, folder) = fake("eng201-junction", "");
        listed_install(&folder, &["Engine/game.dll"]);
        let moved = root.join("other-drive");
        std::fs::rename(folder.join("Engine"), &moved).unwrap();
        if !crate::paths::junction(&folder.join("Engine"), &moved) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        assert_eq!(
            failing_run(
                &steamcmd,
                &folder,
                &format!("{LOGIN}echo x>>\"%~dp0..\\other-drive\\game.dll\"\r\n")
            ),
            (true, true)
        );
        std::fs::remove_dir(folder.join("Engine")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_an_earlier_copy_left_aside_are_not_the_games() {
        let (root, steamcmd, folder) = fake("eng201-swap", "");
        listed_install(&folder, &["game.dll"]);
        std::fs::create_dir_all(folder.join("steamapps")).unwrap();
        let swap = folder.join(format!("{SWAP_PREFIX}0123456789abcdef")).join("old");
        std::fs::create_dir_all(&swap).unwrap();
        std::fs::write(swap.join("appmanifest_2430930.acf"), "x").unwrap();
        assert_eq!(failing_run(&steamcmd, &folder, LOGIN), (false, false));
        assert!(!swap.exists(), "cleared, as before");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn without_the_games_lists_a_run_past_the_login_holds_only_a_server_that_could_start() {
        let (root, steamcmd, folder) = fake("eng201-lists", "");
        // Nothing there can start, as in a first install's download.
        let downloading = format!("{PAST_LOGIN}echo  Update state (0x61) downloading, progress: 0.96 (118228635 / 12311872511)\r\n");
        assert_eq!(failing_run(&steamcmd, &folder, &downloading), (false, false));
        listed_install(&folder, &[]);
        std::fs::remove_file(folder.join(BUILD_LISTS[0])).unwrap();
        assert_eq!(failing_run(&steamcmd, &folder, LOGIN), (false, false));
        assert_eq!(
            failing_run(&steamcmd, &folder, &downloading),
            (true, true),
            "what it did can't be seen"
        );
        // Held only until one works, which is given a file check.
        mark_repair(&folder).unwrap();
        std::fs::write(
            &steamcmd,
            "@echo off\r\necho %* | %SystemRoot%\\System32\\find.exe \"validate\" >nul && echo Success! App '2430930' fully installed.\r\n",
        )
        .unwrap();
        assert!(
            update_marked(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| {})
                .0
                .is_ok()
                && !needs_repair(&folder)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_job_waiting_for_another_one_says_so_and_can_be_cancelled() {
        let (root, steamcmd, folder) = fake("turn", "echo Success! App '2430930' fully installed.\r\n");
        let held = crate::engine::lock(turn_of(&steamcmd));
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let (stop, (done, finished)) = (cancel.clone(), mpsc::channel());
        let waiting = std::thread::spawn(move || {
            let mut lines = Vec::new();
            let result = update(&steamcmd, &folder, false, 1, &cancel, |line| lines.push(line));
            let _ = done.send(());
            (result, lines)
        });
        std::thread::sleep(Duration::from_millis(700));
        stop.store(true, Ordering::Relaxed);
        let ended = finished.recv_timeout(Duration::from_secs(5));
        drop(held);
        let (result, lines) = waiting.join().unwrap();
        assert!(ended.is_ok(), "Cancel ends the wait");
        assert!(result.is_err());
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("Waiting for another SteamCMD job"))
                .count(),
            1,
            "{lines:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_run_that_never_says_it_finished_is_no_update() {
        let (root, steamcmd, folder) = fake("no-verdict", "echo Loading Steam API...OK\r\nexit /b 0\r\n");
        std::fs::create_dir_all(folder.join("steamapps")).unwrap();
        std::fs::write(
            folder.join("steamapps").join(format!("appmanifest_{APP_ID}.acf")),
            "\"AppState\"\n{\n\t\"buildid\"\t\t\"5\"\n}\n",
        )
        .unwrap();
        assert!(
            update(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| {}).is_err(),
            "an install that was there before proves nothing"
        );
        std::fs::write(
            &steamcmd,
            "@echo off\r\necho Success! App '2430930' already up to date.\r\nexit /b 0\r\n",
        )
        .unwrap();
        assert!(update(&steamcmd, &folder, false, 1, &AtomicBool::new(false), |_| {}).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_name_outside_ascii_survives_a_chunk_split() {
        let mut terminal = Terminal::default();
        let text = "Pfad äö 日\n".as_bytes();
        assert!(terminal.feed(&text[..6]).is_empty());
        assert_eq!(terminal.feed(&text[6..]), ["Pfad äö 日"]);
    }

    #[test]
    fn a_code_split_across_chunks_is_kept_whole() {
        let mut terminal = Terminal::default();
        assert!(terminal.feed(b"Hi\x1b[3").is_empty());
        assert_eq!(terminal.feed(b"8;5mThere\n"), ["HiThere"]);
    }

    /// Starts a real download and stops it after 30 seconds. Run by hand with
    /// `cargo test -- --ignored`, with STEAMCMD set to the program and STEAM_APP to a free app.
    #[test]
    #[ignore]
    fn real_steamcmd_reports_progress_while_running() {
        let steamcmd = std::path::PathBuf::from(std::env::var("STEAMCMD").unwrap());
        let folder = std::env::temp_dir().join("hub-steam-test");
        std::fs::create_dir_all(&folder).unwrap();
        let args = [
            "+force_install_dir".to_string(),
            folder.to_string_lossy().into_owned(),
            "+login".into(),
            "anonymous".into(),
            "+app_update".into(),
            std::env::var("STEAM_APP").unwrap(),
            "+quit".into(),
        ];
        let started = std::time::Instant::now();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let timer = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(30));
            timer.store(true, Ordering::Relaxed);
        });
        let mut terminal = Terminal::default();
        let mut stages = Vec::new();
        conpty::run(
            &steamcmd,
            &args,
            steamcmd.parent().unwrap(),
            &cancel,
            |_, _| false,
            |bytes| {
                for line in terminal.feed(bytes) {
                    println!("{:>6.1}s {line}", started.elapsed().as_secs_f32());
                    if let Some(stage) = stage_in(&line) {
                        stages.push((started.elapsed(), stage));
                    }
                }
            },
        )
        .unwrap();
        let percents: Vec<_> = stages.iter().filter(|(_, s)| s.total > 0).collect();
        println!("{} stages, {} with a percentage", stages.len(), percents.len());
        assert!(percents.len() >= 2, "percentages must arrive during the download");
        assert!(
            percents[0].0 < started.elapsed() - std::time::Duration::from_secs(1),
            "they must arrive before the end"
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn reads_the_public_branch_build() {
        let text = "\"depots\" { \"branches\" { \"public\" { \"buildid\" \"123456\" } \"beta\" { \"buildid\" \"9\" } } }";
        assert_eq!(parse_public_build(text).as_deref(), Some("123456"));
        assert_eq!(parse_public_build("nothing"), None);
        assert_eq!(
            parse_public_build(
                "\"branches\"
{
\"public\"	\"unavailable\"
\"beta\"
{
\"buildid\"	\"999\"
}
}"
            ),
            None,
            "public with no block of its own"
        );
        assert_eq!(
            parse_public_build("\"branches\"\n{\n\"public\"\n{\n\"buildid\"\t\"\"\n}\n}"),
            None,
            "an empty id isn't a build"
        );
        assert_eq!(
            parse_public_build("\"branches\"\n{\n\"public\"\n{\n\"timeupdated\"\t\"1\"\n}\n\"beta\"\n{\n\"buildid\"\t\"999\"\n}\n}"),
            None,
            "a later branch's id isn't the public one"
        );
        assert_eq!(
            parse_public_build("AppID : 1690800, change number : 0/0\n\"1690800\"\n{\n}\n"),
            None,
            "the empty first answer"
        );
    }

    #[test]
    fn validate_flag_is_optional() {
        let plain = arguments(Path::new("C:/ark"), false, None);
        assert!(!plain.contains(&"validate".to_string()));
        assert_eq!(plain.last().unwrap(), "+quit");
        assert!(arguments(Path::new("C:/ark"), true, None).contains(&"validate".to_string()));
    }

    #[test]
    fn dropped_files_preserves_manifest_path_casing_for_case_sensitive_filesystems() {
        let (root, cache, server) = copy_folders("dropped-case");
        let paks = server.join("ShooterGame").join("Content").join("Paks");
        std::fs::create_dir_all(&paks).unwrap();
        std::fs::write(paks.join("OldMap.pak"), "old").unwrap();
        std::fs::write(paks.join("OldMap.ucas"), "old").unwrap();
        std::fs::write(paks.join("OldMap.utoc"), "old").unwrap();
        std::fs::write(
            server.join("Manifest_UFSFiles_Win64.txt"),
            "ShooterGame/Content/Paks/OldMap.pak\t2026-11-14T20:13:39.875Z\n",
        )
        .unwrap();
        std::fs::write(server.join("Manifest_NonUFSFiles_Win64.txt"), "").unwrap();
        std::fs::write(cache.join("Manifest_UFSFiles_Win64.txt"), "").unwrap();
        std::fs::write(cache.join("Manifest_NonUFSFiles_Win64.txt"), "").unwrap();
        let found = dropped_files(&cache, &server);
        assert_eq!(
            found,
            vec![paks.join("OldMap.ucas"), paks.join("OldMap.utoc"), paks.join("OldMap.pak")]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_list_line_that_leads_to_a_save_or_a_plugin_never_picks_it_for_deletion() {
        let (root, cache, server) = copy_folders("dropped-links");
        let game = server.join("ShooterGame");
        let put = |path: PathBuf| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "keep").unwrap();
        };
        for file in [
            "Saved/SavedArks/world.ark",
            "Binaries/Win64/plugin.dll",
            "Content/Paks/Old.pak",
            "Moved/world.ark",
        ] {
            put(game.join(file));
        }
        let linked = crate::paths::junction(&game.join("Content").join("Link"), &game.join("Saved"));
        let moved = crate::paths::junction(&game.join("Content").join("Other"), &game.join("Moved"));
        assert!(linked && moved || !cfg!(windows), "the links are what this looks at");
        let lines = [
            "ShooterGame/Saved./SavedArks/world.ark",
            "ShooterGame./Saved/SavedArks/world.ark",
            "ShooterGame/Saved/SavedArks/world.ark",
            "ShooterGame/SAVED/SavedArks/world.ark.",
            "ShooterGame/Binaries./Win64/plugin.dll",
            "ShooterGame/Binaries /Win64/plugin.dll",
            "ShooterGame/Content/Link/SavedArks/world.ark",
            "ShooterGame/Content/Other/world.ark",
            "ShooterGame/Content/../Saved/SavedArks/world.ark",
            "ShooterGame/Content/Paks/Old.pak",
        ];
        std::fs::write(server.join("Manifest_UFSFiles_Win64.txt"), lines.join("\t1\n")).unwrap();
        std::fs::write(server.join("Manifest_NonUFSFiles_Win64.txt"), "").unwrap();
        std::fs::write(cache.join("Manifest_UFSFiles_Win64.txt"), "").unwrap();
        std::fs::write(cache.join("Manifest_NonUFSFiles_Win64.txt"), "").unwrap();
        assert_eq!(dropped_files(&cache, &server), [server.join("ShooterGame/Content/Paks/Old.pak")]);
        let _ = std::fs::remove_dir(game.join("Content/Link"));
        let _ = std::fs::remove_dir(game.join("Content/Other"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_verification_file_and_sweep_handle_missing_locked_and_stale_files() {
        let root = crate::paths::TestDir::new("steam-verify-cleanup");
        std::fs::create_dir_all(&*root).unwrap();
        let stale = root.join(".steamcmd-0123456789abcdef.exe");
        let keep = root.join(".steamcmd-not-hex.exe");
        std::fs::write(&stale, b"old").unwrap();
        std::fs::write(&keep, b"keep").unwrap();
        sweep_stale_steamcmd_checks(&root);
        assert!(!stale.exists());
        assert!(keep.exists());

        let missing = root.join(".steamcmd-fedcba9876543210.exe");
        assert!(cleanup_verification_file(&missing, Ok(())).is_ok());

        let locked = root.join(".steamcmd-1111222233334444.exe");
        std::fs::write(&locked, b"verified").unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _pin = std::fs::File::options().read(true).share_mode(1).open(&locked).unwrap();
            assert!(
                cleanup_verification_file(&locked, Ok(())).is_ok(),
                "a transient AV lock must not fail a verified SteamCMD install"
            );
            assert!(cleanup_verification_file(&locked, Err(io::Error::other("bad sig")))
                .unwrap_err()
                .to_string()
                .contains("bad sig"));
        }
    }

    #[test]
    fn latest_release_waits_for_steamcmd_turn_while_background_poll_returns_none() {
        let root = crate::paths::TestDir::new("steam-release-wait");
        std::fs::create_dir_all(&*root).unwrap();
        let fake = root.join("steamcmd-wait-test");
        let guard = turn_of(&fake).lock().unwrap();
        assert_eq!(latest_app_info(&fake), None, "background poll must not block on WouldBlock");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();
        let fake_worker = fake.clone();
        let handle = std::thread::spawn(move || latest_release(&fake_worker, PUBLIC_BRANCH, 0, &cancel_worker));
        std::thread::sleep(Duration::from_millis(120));
        assert!(!handle.is_finished(), "latest_release must wait instead of failing on WouldBlock");
        cancel.store(true, Ordering::Relaxed);
        let err = handle.join().unwrap().unwrap_err();
        drop(guard);
        assert!(err.to_string().contains("cancelled"), "{err}");
    }

    #[test]
    fn remove_server_api_refuses_linked_arkapi_folder() {
        let root = crate::paths::TestDir::new("steam-api-link");
        let win64 = root.join("Win64");
        let outside = root.join("outside");
        std::fs::create_dir_all(&win64).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"keep").unwrap();
        let link = win64.join("ArkApi");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .status()
                .unwrap();
            assert!(status.success());
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(remove_server_api(&win64).is_err());
        assert!(outside.join("secret.txt").is_file());
    }
}
