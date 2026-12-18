// Windows test program run under Proton to see what a game would see.
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::time::Duration;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SysTime { y: u16, mo: u16, dow: u16, d: u16, h: u16, mi: u16, s: u16, ms: u16 }
#[repr(C)]
struct Tz { bias: i32, std_name: [u16; 32], std_date: SysTime, std_bias: i32, dl_name: [u16; 32], dl_date: SysTime, dl_bias: i32 }
#[repr(C)]
#[derive(Default)]
struct Overlapped { internal: usize, high: usize, offset: u32, offset_high: u32, event: usize }
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn GetTimeZoneInformation(tz: *mut Tz) -> u32;
    fn GetLocalTime(t: *mut SysTime);
    fn GetActiveProcessorCount(group: u16) -> u32;
    fn GetProcessAffinityMask(p: isize, a: *mut usize, b: *mut usize) -> i32;
    fn GetCurrentProcess() -> isize;
    fn LockFileEx(h: isize, flags: u32, r: u32, lo: u32, hi: u32, o: *mut Overlapped) -> i32;
    fn GetLastError() -> u32;
    fn SetConsoleCtrlHandler(h: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
}
#[link(name = "crypt32")]
unsafe extern "system" {
    fn CertOpenSystemStoreW(prov: usize, name: *const u16) -> usize;
    fn CertOpenStore(prov: usize, enc: u32, h: usize, flags: u32, para: *const u16) -> usize;
    fn CertAddEncodedCertificateToStore(store: usize, enc: u32, der: *const u8, len: u32, how: u32, out: usize) -> i32;
    fn CertCloseStore(store: usize, flags: u32) -> i32;
    fn CertEnumCertificatesInStore(store: usize, prev: usize) -> usize;
    fn CertGetNameStringW(cert: usize, kind: u32, flags: u32, para: usize, out: *mut u16, len: u32) -> u32;
}
unsafe extern "system" fn ctrl(kind: u32) -> i32 {
    say(&format!("CTRL {kind}"));
    1
}

fn cmdline() -> String {
    unsafe {
        let p = GetCommandLineW();
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}
fn say(s: &str) {
    println!("{s}");
    let _ = std::io::stdout().flush();
    // Proton does not pass its standard output on to a console program.
    if let Ok(path) = std::env::var("PROBE_OUT") {
        let _ = OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| writeln!(f, "{s}"));
    }
}
fn num(s: Option<&String>, d: u64) -> u64 {
    s.and_then(|s| s.parse().ok()).unwrap_or(d)
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let verb = a.get(1).cloned().unwrap_or_default();
    say(&format!("START pid={} verb={verb}", std::process::id()));
    match verb.as_str() {
        "args" => {
            say(&format!("CMDLINE {}", cmdline()));
            for x in &a[2..] {
                say(&format!("ARG <{x}>"));
            }
        }
        // Starts the program on line 1 of a UTF-8 file with line 2 as its raw command line.
        "relay" => {
            let text = std::fs::read_to_string(&a[2]).unwrap();
            let (program, line) = text.trim_end_matches(['\r', '\n']).split_once('\n').unwrap();
            let s = std::process::Command::new(program.trim_end()).raw_arg(line).status();
            say(&format!("RELAY {s:?}"));
        }
        "tcp" => {
            let l = match TcpListener::bind(a[2].as_str()) {
                Ok(l) => l,
                Err(e) => return say(&format!("BINDERR {e:?}")),
            };
            say(&format!("BOUND {:?}", l.local_addr()));
            let mut all = vec![];
            for mut s in l.incoming().flatten() {
                let mut b = [0; 64];
                let n = s.read(&mut b).unwrap_or(0);
                let _ = s.write_all(&b[..n]);
                say(&format!("ACCEPT {:?}", s.peer_addr()));
                all.push(s);
            }
        }
        // udp <addr:port> <tag>: echoes with a tag.
        "udp" => {
            let u = match UdpSocket::bind(a[2].as_str()) {
                Ok(u) => u,
                Err(e) => return say(&format!("BINDERR {e:?}")),
            };
            say(&format!("BOUND {:?}", u.local_addr()));
            let tag = a.get(3).cloned().unwrap_or_default();
            let mut b = [0; 512];
            loop {
                match u.recv_from(&mut b) {
                    Ok((n, p)) => {
                        say(&format!("GOT {p} {:?}", String::from_utf8_lossy(&b[..n])));
                        let _ = u.send_to(&[tag.as_bytes(), b":", &b[..n]].concat(), p);
                    }
                    Err(e) => say(&format!("RECVERR {e:?}")),
                }
            }
        }
        // hold <file> <r|w|rw|a> <share bits> <seconds>
        "hold" => {
            let m = a[3].as_str();
            let f = OpenOptions::new().read(m.contains('r')).write(m.contains('w')).append(m.contains('a')).share_mode(num(a.get(4), 7) as u32).open(&a[2]);
            say(&format!("OPEN {:?}", f.as_ref().map(|_| ()).map_err(|e| e.raw_os_error())));
            if let Ok(mut f) = f {
                std::thread::sleep(Duration::from_secs(num(a.get(5), 60)));
                if m != "r" {
                    say(&format!("WRITE {:?}", f.write_all(b"late").map_err(|e| e.to_string())));
                }
            }
        }
        // lock <file> <s|x> <offset> <len> <seconds>: the byte ranges SQLite takes on Windows.
        "lock" => {
            let f = OpenOptions::new().read(true).write(true).share_mode(7).open(&a[2]).unwrap();
            let mut o = Overlapped { offset: num(a.get(4), 0x4000_0002) as u32, ..Default::default() };
            let flags = 1 | if a[3] == "x" { 2 } else { 0 };
            let ok = unsafe { LockFileEx(f.as_raw_handle() as isize, flags, 0, num(a.get(5), 510) as u32, 0, &mut o) };
            say(&format!("LOCK {ok} err={}", unsafe { GetLastError() }));
            std::thread::sleep(Duration::from_secs(num(a.get(6), 60)));
        }
        "ls" => {
            for e in std::fs::read_dir(&a[2]).unwrap() {
                say(&format!("ENTRY {:?}", e.unwrap().file_name()));
            }
        }
        "cat" => say(&format!("CAT {:?}", std::fs::read_to_string(&a[2]))),
        "put" => say(&format!("PUT {:?}", std::fs::write(&a[2], &a[3]))),
        "mv" => say(&format!("MV {:?}", std::fs::rename(&a[2], &a[3]))),
        "env" => {
            for (k, v) in std::env::vars() {
                if a.get(2).is_none_or(|p| k.to_lowercase().contains(p.as_str())) {
                    say(&format!("ENV {k}={v}"));
                }
            }
        }
        "info" => unsafe {
            let mut tz: Tz = std::mem::zeroed();
            let r = GetTimeZoneInformation(&mut tz);
            let n = String::from_utf16_lossy(&tz.std_name);
            let mut t = SysTime::default();
            GetLocalTime(&mut t);
            let (mut p, mut s) = (0, 0);
            GetProcessAffinityMask(GetCurrentProcess(), &mut p, &mut s);
            say(&format!("TZ bias={} kind={r} name={} local={:02}:{:02}", tz.bias, n.trim_end_matches('\0'), t.h, t.mi));
            say(&format!("CPU par={:?} active={} mask={p:x}/{s:x} NUMBER_OF_PROCESSORS={:?}", std::thread::available_parallelism(), GetActiveProcessorCount(0xffff), std::env::var("NUMBER_OF_PROCESSORS")));
        },
        // certadd <machine store> <DER file>
        "certadd" => unsafe {
            let wide: Vec<u16> = a[2].encode_utf16().chain([0]).collect();
            let der = std::fs::read(&a[3]).unwrap();
            let store = CertOpenStore(10, 0, 0, 0x20000, wide.as_ptr());
            say(&format!("ADDED {}", CertAddEncodedCertificateToStore(store, 1, der.as_ptr(), der.len() as u32, 3, 0)));
            CertCloseStore(store, 0);
        },
        "certs" => unsafe {
            for name in ["ROOT", "CA"] {
                let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
                let store = CertOpenSystemStoreW(0, wide.as_ptr());
                let (mut cert, mut n, mut amazon) = (0, 0, vec![]);
                loop {
                    cert = CertEnumCertificatesInStore(store, cert);
                    if cert == 0 {
                        break;
                    }
                    n += 1;
                    let mut text = [0u16; 200];
                    let len = CertGetNameStringW(cert, 4, 0, 0, text.as_mut_ptr(), 200);
                    let text = String::from_utf16_lossy(&text[..len.max(1) as usize - 1]);
                    if text.contains("Amazon") || text.contains("Starfield") {
                        amazon.push(text);
                    }
                }
                say(&format!("CERTS {name} {n} {amazon:?}"));
            }
        },
        "crash" => unsafe { std::ptr::null_mut::<u32>().write_volatile(1) },
        "sleep" => {
            unsafe { SetConsoleCtrlHandler(Some(ctrl), 1) };
            std::thread::sleep(Duration::from_secs(num(a.get(2), 60)));
        }
        _ => say("unknown"),
    }
    say("END");
}
