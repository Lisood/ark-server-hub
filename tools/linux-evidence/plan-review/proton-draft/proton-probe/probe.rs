// A small Windows program that reports what a game sees under Proton. Built and run by ../test_proton_runner.py
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt};
use std::time::Duration;

#[repr(C)]
#[derive(Default)]
struct Overlapped { internal: usize, high: usize, offset: u32, offset_high: u32, event: usize }
#[repr(C)]
struct TimeZone { bias: i32, rest: [u32; 48] }
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn GetTimeZoneInformation(zone: *mut TimeZone) -> u32;
    fn LockFileEx(file: isize, flags: u32, reserved: u32, low: u32, high: u32, at: *mut Overlapped) -> i32;
}

fn say(text: &str) {
    println!("{text}");
    // Proton does not pass its standard output on to a console program, so the caller reads a file.
    if let Ok(path) = std::env::var("PROBE_OUT") {
        let _ = OpenOptions::new().create(true).append(true).open(path).and_then(|mut file| writeln!(file, "{text}"));
    }
}

fn wait(seconds: &str) {
    std::thread::sleep(Duration::from_secs(seconds.parse().unwrap()));
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    say("START");
    match a[1].as_str() {
        "args" => {
            let line = unsafe {
                let start = GetCommandLineW();
                let length = (0..).find(|&at| *start.add(at) == 0).unwrap();
                String::from_utf16_lossy(std::slice::from_raw_parts(start, length))
            };
            say(&format!("LINE {line}"));
        }
        // relay <file>: line 1 of the file is a program, line 2 its raw command line.
        "relay" => {
            let text = std::fs::read_to_string(&a[2]).unwrap();
            let (program, line) = text.trim_end().split_once('\n').unwrap();
            std::process::Command::new(program).raw_arg(line).status().unwrap();
        }
        "tcp" => match TcpListener::bind(a[2].as_str()) {
            Err(error) => say(&format!("REFUSED {:?}", error.raw_os_error())),
            Ok(listener) => {
                say("BOUND");
                for mut stream in listener.incoming().flatten() {
                    let mut byte = [0];
                    let _ = stream.read(&mut byte).and_then(|_| stream.write(&byte));
                }
            }
        },
        "udp" => match UdpSocket::bind(a[2].as_str()) {
            Err(error) => say(&format!("REFUSED {:?}", error.raw_os_error())),
            Ok(_socket) => {
                say("BOUND");
                wait("60");
            }
        },
        // hold <file> <r|rw> <share bits>
        "hold" => {
            let file = OpenOptions::new().read(true).write(a[3] == "rw").share_mode(a[4].parse().unwrap()).open(&a[2]);
            say(&format!("OPEN {:?}", file.as_ref().err().and_then(|error| error.raw_os_error()).unwrap_or(0)));
            wait("60");
        }
        // lock <file>: the shared byte range SQLite takes.
        "lock" => {
            let file = OpenOptions::new().read(true).write(true).share_mode(7).open(&a[2]).unwrap();
            let mut at = Overlapped { offset: 0x4000_0002, ..Default::default() };
            say(&format!("LOCK {}", unsafe { LockFileEx(file.as_raw_handle() as isize, 1, 0, 510, 0, &mut at) }));
            wait("60");
        }
        "info" => {
            let mut zone = TimeZone { bias: 0, rest: [0; 48] };
            unsafe { GetTimeZoneInformation(&mut zone) };
            say(&format!("INFO bias={} cpus={}", zone.bias, std::thread::available_parallelism().unwrap()));
        }
        "sleep" => wait(&a[2]),
        _ => say("unknown"),
    }
    say("END");
}
