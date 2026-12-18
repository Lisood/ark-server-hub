//! Uses the daemon's TLS and database crates, so a missing system library or a wrong TLS choice shows here.
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tungstenite::{client_tls, client_tls_with_config, stream::MaybeTlsStream, Connector};

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--panic") => linux_contract::deliberate_panic(main as *const () as usize),
        Some("--wss") => {
            let (_, answer) = tungstenite::connect(std::env::args().nth(2).expect("a wss address")).expect("wss");
            return println!("wss {}", answer.status());
        }
        Some("--self-test") => self_test(),
        _ => println!("linux-contract daemon {}", env!("CARGO_PKG_VERSION")),
    }
}

fn self_test() {
    let version: String = rusqlite::Connection::open_in_memory().unwrap().query_row("select sqlite_version()", [], |row| row.get(0)).unwrap();
    println!("sqlite {version}");

    let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = made.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
    let server = Arc::new(rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(vec![cert.clone()], key).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Takes a websocket, then says nothing more.
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tls = rustls::StreamOwned::new(rustls::ServerConnection::new(server.clone()).unwrap(), stream);
            std::thread::spawn(move || {
                if let Ok(_socket) = tungstenite::accept(tls) {
                    std::thread::sleep(Duration::from_secs(30));
                }
            });
        }
    });
    let address = format!("wss://localhost:{port}/");
    let tcp = || TcpStream::connect(("127.0.0.1", port)).unwrap();
    let refused = client_tls(&address, tcp()).expect_err("an untrusted certificate must be refused").to_string();
    println!("wss untrusted: {refused}");
    assert!(refused.contains("UnknownIssuer"));
    let refused = ureq::get(format!("https://localhost:{port}/")).call().expect_err("an untrusted certificate must be refused").to_string();
    println!("https untrusted: {refused}");
    assert!(refused.contains("UnknownIssuer"));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let client = Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
    let (mut socket, answer) = client_tls_with_config(&address, tcp(), None, Some(Connector::Rustls(client))).expect("a trusted certificate");
    println!("wss trusted: {}", answer.status());
    match socket.get_ref() {
        MaybeTlsStream::Rustls(stream) => stream.sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap(),
        _ => panic!("not TLS"),
    }
    let began = Instant::now();
    let stalled = socket.read().expect_err("a silent server").to_string();
    println!("read timeout after {:.1} s: {stalled}", began.elapsed().as_secs_f32());
    assert!(began.elapsed() < Duration::from_secs(5));
}
