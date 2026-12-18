//! What the Rust standard library does on Linux, and what the Hub's own path helpers answer there.
//! Built and run by tools/test_linux_platform.py, which writes the helpers it finds in the Hub's
//! source to hub.rs. Prints one JSON line per case; `expect` is the answer the port needs.
#![allow(dead_code)]
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

#[cfg(hub)]
include!("hub.rs");

fn case(name: &str, seen: impl std::fmt::Debug, expect: impl std::fmt::Debug) {
    let (seen, expect) = (format!("{seen:?}"), format!("{expect:?}"));
    let status = if seen == expect { "PASS" } else { "FAIL" };
    println!("{{\"case\": {name:?}, \"status\": {status:?}, \"seconds\": 0, \"observed\": {:?}}}", if seen == expect { seen } else { format!("{seen}, wanted {expect}") });
}

fn mode_after(from: u32, readonly: bool) -> u32 {
    let path = Path::new("/tmp/mode");
    fs::write(path, "x").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(from)).unwrap();
    let mut now = fs::metadata(path).unwrap().permissions();
    now.set_readonly(readonly);
    fs::set_permissions(path, now).unwrap();
    let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
    fs::remove_file(path).unwrap();
    mode
}

fn kind<T>(result: io::Result<T>) -> String {
    result.map_or_else(|error| format!("{:?}", error.kind()), |_| "ok".into())
}

fn std_cases() {
    case("std-set-readonly-false-0400", format!("{:o}", mode_after(0o400, false)), "622");
    case("std-set-readonly-false-0444", format!("{:o}", mode_after(0o444, false)), "666");
    case("std-set-readonly-true-0600", format!("{:o}", mode_after(0o600, true)), "400");
    case("std-absolute-keeps-dotdot", std::path::absolute("/srv/a/./new/../../other").unwrap(), "/srv/a/new/../../other");
    case("std-backslash-is-a-name", (Path::new(r"C:\a\b").is_absolute(), Path::new(r"a\b").components().count()), (false, 1));
    case("std-mapped-loopback", {
        let ip: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        (ip.is_loopback(), ip.to_canonical().is_loopback())
    }, (false, true));
    case("std-errno-kinds", [17, 18, 20, 21, 39, 3, 15, 123, 32, 33].map(|code| format!("{:?}", io::Error::from_raw_os_error(code).kind())),
        ["AlreadyExists", "CrossesDevices", "NotADirectory", "IsADirectory", "DirectoryNotEmpty", "Uncategorized", "Uncategorized", "Uncategorized", "BrokenPipe", "Uncategorized"]);

    let v6 = TcpListener::bind("[::]:0").unwrap();
    let port = v6.local_addr().unwrap().port();
    case("std-v4-any-after-v6-any", kind(TcpListener::bind(("0.0.0.0", port))), "AddrInUse");
    case("std-v4-loopback-after-v6-any", kind(TcpListener::bind(("127.0.0.1", port))), "AddrInUse");
    let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let (_peer, from) = v6.accept().unwrap();
    case("std-v4-peer-on-v6-any", (from.ip().to_string(), from.ip().is_loopback()), ("::ffff:127.0.0.1", false));
    drop((v6, client));

    let any = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = any.local_addr().unwrap().port();
    case("std-specific-after-any", kind(TcpListener::bind(("127.0.0.1", port))), "AddrInUse");
    drop(any);
    let one = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = one.local_addr().unwrap().port();
    case("std-any-after-specific", kind(TcpListener::bind(("0.0.0.0", port))), "AddrInUse");
    case("std-other-specific-address", kind(TcpListener::bind(("127.0.0.2", port))), "ok");

    // The server closes first, so its side waits; then, the listener and an accepted connection still up.
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let (mut peer, _) = one.accept().unwrap();
    peer.write_all(b"bye").unwrap();
    drop(peer);
    client.read_to_end(&mut Vec::new()).unwrap();
    drop(client);
    drop(one);
    let table = fs::read_to_string("/proc/net/tcp").unwrap();
    let waits = table.lines().any(|line| line.contains(&format!("0100007F:{port:04X} ")) && line.contains(" 06 "));
    case("std-rebind-in-time-wait", (waits, kind(TcpListener::bind(("127.0.0.1", port)))), (true, "ok"));
    case("std-rebind-with-live-connection", {
        let one = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = one.local_addr().unwrap();
        let _client = TcpStream::connect(address).unwrap();
        let _peer = one.accept().unwrap();
        drop(one);
        kind(TcpListener::bind(address))
    }, "ok");
    case("std-privileged-port", kind(TcpListener::bind("127.0.0.1:80")), "PermissionDenied");
    case("std-absent-address", kind(TcpListener::bind("203.0.113.9:0")), "AddrNotAvailable");

    // std's lock is flock(2), and its descriptors are not inherited.
    case("std-file-lock", {
        let open = || fs::File::create("/tmp/hub.lock").unwrap();
        let first = open();
        first.lock().unwrap();
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let held = open().try_lock().is_err();
        drop(first);
        let freed = open().try_lock().is_ok();
        child.kill().unwrap();
        child.wait().unwrap();
        (held, freed)
    }, (true, true));
    let _ = fs::create_dir_all("/tmp/r/empty");
    let _ = fs::create_dir_all("/tmp/r/dir");
    case("std-rename-replaces-an-empty-folder", kind(fs::rename("/tmp/r/dir", "/tmp/r/empty")), "ok");
}

#[cfg(not(hub))]
fn hub_cases() {}

#[cfg(hub)]
fn hub_cases() {
    // The runner's own empty folder when it gives one (--local), else the container's /tmp/hub.
    let t = std::env::var("HUB_PROBE_DIR").unwrap_or_else(|_| "/tmp/hub".into());
    fn p(path: &str) -> &Path {
        Path::new(path)
    }
    let at = |rest: &str| format!("{t}/{rest}");
    let _ = fs::remove_dir_all(&t);
    for folder in ["ark/Saved", "ARK/Saved", "other"] {
        fs::create_dir_all(p(&t).join(folder)).unwrap();
    }
    symlink(at("ARK"), at("ark/away")).unwrap();
    case("hub-contains-nested", contains_folder(p("/srv/ark"), p("/srv/ark/x")), true);
    case("hub-contains-itself", contains_folder(p("/srv/ark"), p("/srv/ark/")), true);
    case("hub-contains-sibling", contains_folder(p("/srv/ark"), p("/srv/ark2")), false);
    case("hub-contains-other-case", contains_folder(p("/srv/ark"), p("/srv/ARK")), false);
    case("hub-contains-dotdot", contains_folder(p("/srv/ark"), p("/srv/ark/../other")), false);
    case("hub-moved-path", moved_path("/srv/ark/Backups", "/srv/ark", "/new"), Some("/new/Backups"));
    case("hub-same-folder-other-case-missing", same_folder(p("/srv/Ark"), p("/srv/ark")), false);
    case("hub-same-folder-other-case-on-disk", same_folder(p(&at("ark")), p(&at("ARK"))), false);
    // LINUX_RELEASE_PLAN.md "Path comparison": reject a host path with a `..` component before resolving it.
    case("hub-same-folder-dotdot-missing", same_folder(p("/srv/new/../ark"), p("/srv/ark")), false);
    case("hub-backslash-name-is-not-a-folder", same_folder(p(r"/srv/a\b"), p("/srv/a/b")), false);
    case("hub-same-written-other-case", same_written("/srv/Ark/", "/srv/ark"), false);
    case("hub-within-other-case", within(p(&at("ARK/Saved")), p(&at("ark"))).unwrap(), false);
    case("hub-resolve-missing-dotdot", kind(resolve(p(&at("ark/new/../../other")))), "InvalidInput");
    case("hub-inside-plain", kind(ensure_inside(p(&at("ark/Saved/x")), p(&at("ark")))), "ok");
    case("hub-inside-link-out", kind(ensure_inside(p(&at("ark/away/x")), p(&at("ark")))), "Other");
    case("hub-inside-missing-dotdot", {
        let dest = at("ark/new/../../other/x");
        let checked = kind(ensure_inside(p(&dest), p(&at("ark"))));
        // What a writer does next with a path that was allowed.
        fs::create_dir_all(at("ark/new")).unwrap();
        let wrote = fs::write(&dest, "escaped").is_ok() && p(&at("other/x")).exists();
        let _ = fs::remove_dir(at("ark/new"));
        if checked == "ok" { format!("ok, and the write landed outside: {wrote}") } else { "refused".into() }
    }, "refused");
    // A disk mounted below a folder that is gone with it.
    case("hub-reachable-unplugged-disk", reachable(p(&at("media/nobody/usb/Backups"))), false);
    case("hub-missing-means-eisdir", missing(&io::Error::from_raw_os_error(21)), false);
    case("hub-missing-means-enomedium", missing(&io::Error::from_raw_os_error(123)), false);
    case("hub-missing-means-enolink", missing(&io::Error::from_raw_os_error(67)), false);
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("hub") { hub_cases() } else { std_cases() }
}
