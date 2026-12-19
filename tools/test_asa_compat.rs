//! Standalone compatibility tests for Hub code that also runs without the Windows desktop.
//! From app/: cargo test --locked --manifest-path tools/asa-compat/Cargo.toml
//! For the read-only live tests, set HUB_SERVER_EXE to ArkAscendedServer.exe
//! from the Windows dedicated server, or HUB_TEST_RCON_ADDR and HUB_TEST_RCON_PASSWORD
//! to an empty test server's address and admin password, then run the matching ignored test.
#![allow(dead_code)]

#[path = "../src/arkversion.rs"]
mod arkversion;
#[path = "../src/catalog.rs"]
mod catalog;
#[path = "../src/rcon.rs"]
mod rcon;

#[test]
#[ignore = "requires an empty, running ASA test server"]
fn reads_empty_roster_from_live_asa() {
    use std::net::ToSocketAddrs;
    let address = std::env::var("HUB_TEST_RCON_ADDR").expect("HUB_TEST_RCON_ADDR");
    let password = std::env::var("HUB_TEST_RCON_PASSWORD").expect("HUB_TEST_RCON_PASSWORD");
    let endpoint = address.to_socket_addrs().expect("resolve host:port").find(|addr| addr.is_ipv4())
        .expect("IPv4 address for test server");
    // During map load even authentication can succeed minutes before the
    // first command. Retry only this read-only probe on a fresh connection.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let (mut client, first) = loop {
        let probe = rcon::Rcon::connect(endpoint, &password).and_then(|mut client| {
            let reply = client.run_checked("ListPlayers").map_err(|(_, error)| error)?;
            Ok((client, reply))
        });
        match probe {
            Ok(ready) => break ready,
            Err(error) if std::time::Instant::now() < deadline && matches!(error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut |
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof) => {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            Err(error) => panic!("read initial test server roster: {error}"),
        }
    };
    // The second request must succeed on the same connection without a retry.
    for reply in [first, client.run_checked("ListPlayers").expect("second ListPlayers response")] {
        assert!(reply.complete, "incomplete roster");
        assert!(
            reply.text.trim().trim_end_matches('.').eq_ignore_ascii_case("No Players Connected"),
            "expected the empty test server's roster, received {:?}",
            reply.text.chars().take(120).collect::<String>()
        );
    }
}

#[test]
#[ignore = "saves an empty disposable cluster world"]
fn saves_disposable_cluster_world() {
    use std::net::ToSocketAddrs;
    assert_eq!(std::env::var("HUB_DISPOSABLE_CLUSTER").as_deref(), Ok("1"));
    let address = std::env::var("HUB_TEST_RCON_ADDR").unwrap();
    let password = std::env::var("HUB_TEST_RCON_PASSWORD").unwrap();
    let endpoint = address.to_socket_addrs().unwrap().find(|addr| addr.is_ipv4()).unwrap();
    let mut client = rcon::Rcon::connect(endpoint, &password).expect("authenticate");
    let roster = client.run_checked("ListPlayers").expect("read roster");
    assert!(roster.complete && roster.text.trim().trim_end_matches('.').eq_ignore_ascii_case("No Players Connected"));
    client.run_checked("SaveWorld").expect("send SaveWorld");
}
