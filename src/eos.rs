//! Lookups on Epic Online Services: is a server in the game's public list, and what is a player
//! called. Supports overrides for the default ARK client details.
use crate::engine::lock;
use crate::net;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const API: &str = "https://api.epicgames.dev";
const TOKEN_LIFE: Duration = Duration::from_secs(55 * 60);
const MAX_SESSIONS: u32 = 50;
const CLIENT_NAME: &str = "ArkServerHub";
const PLAYER_ID_LENGTH: usize = 32;

#[derive(Clone, PartialEq, Eq)]
pub struct Keys {
    pub client: String,
    pub secret: String,
    pub deployment: String,
}

impl Default for Keys {
    fn default() -> Self {
        // The game's own public client values, not a person's account.
        Self {
            client: "xyza7891qC5rMxf0e76B4lGe5qePQXNy".into(),
            secret: "14BiZqLRckVJ49d9fZY0/nUoyo+dQ2Z7k8urInugvH4".into(),
            deployment: "ad9a8feffb3b4b2ca315546f038c3ae2".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Presence {
    Listed,
    Missing,
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    pub presence: Presence,
    /// Where else the list has this session name.
    pub others: Vec<(String, u16)>,
    /// The internal name of the map it is running, when every session at this server's address and port agrees.
    pub map: Option<String>,
}

static TOKEN: Mutex<Option<(Keys, String, Instant)>> = Mutex::new(None);

use crate::hashing::to_base64;

/// In plain words, and without the details that were sent.
fn explain(error: &ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(401 | 403) => "Epic refused these details".to_string(),
        ureq::Error::StatusCode(429) => busy_text(),
        ureq::Error::StatusCode(code) => format!("Epic answered with error {code}"),
        _ => "Epic couldn't be reached".to_string(),
    }
}

fn busy_text() -> String {
    "Epic is busy, so try again in a minute".to_string()
}

fn read_reply(reply: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, String> {
    let mut reply = reply.map_err(|e| explain(&e))?;
    if !reply.status().is_success() {
        return Err(match reply.status().as_u16() {
            429 => busy_text(),
            code => format!("Epic answered with error {code}"),
        });
    }
    reply
        .body_mut()
        .read_json()
        .map_err(|_| "Epic sent a reply that can't be read".to_string())
}

fn read_token(reply: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<String, String> {
    let value = read_reply(reply)?;
    value["access_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "Epic sent no sign-in token".to_string())
}

/// Signs in as a device, then swaps that for a token the game's services accept.
fn new_token(keys: &Keys) -> Result<String, String> {
    if keys.deployment.is_empty() || !keys.deployment.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("The deployment ID should only have letters and digits".to_string());
    }
    let basic = format!("Basic {}", to_base64(format!("{}:{}", keys.client, keys.secret).as_bytes()));
    let device = net::epic()
        .post(format!("{API}/auth/v1/accounts/deviceid"))
        .header("Authorization", &basic)
        .content_type("application/x-www-form-urlencoded")
        .send("deviceModel=PC");
    let device = read_token(device)?;
    let form = [
        ("grant_type", "external_auth"),
        ("external_auth_type", "deviceid_access_token"),
        ("external_auth_token", device.as_str()),
        ("nonce", CLIENT_NAME),
        ("deployment_id", keys.deployment.as_str()),
        ("display_name", CLIENT_NAME),
    ];
    read_token(
        net::epic()
            .post(format!("{API}/auth/v1/oauth/token"))
            .header("Authorization", &basic)
            .send_form(form),
    )
}

/// A saved token while it lasts, or a new one.
fn sign_in(keys: &Keys) -> Result<String, String> {
    if let Some((_, token, _)) = lock(&TOKEN)
        .as_ref()
        .filter(|(saved, _, ends)| saved == keys && Instant::now() < *ends)
    {
        return Ok(token.clone());
    }
    let token = new_token(keys)?;
    *lock(&TOKEN) = Some((keys.clone(), token.clone(), Instant::now() + TOKEN_LIFE));
    Ok(token)
}

/// Sends a request with a token, signing in again once if Epic says it has run out.
fn post(keys: &Keys, url: &str, body: &Value) -> Result<Value, String> {
    let send = |token: String| {
        net::epic()
            .post(url)
            .header("Authorization", &format!("Bearer {token}"))
            .send_json(body)
    };
    let reply = match send(sign_in(keys)?) {
        Err(ureq::Error::StatusCode(401)) => {
            *lock(&TOKEN) = None;
            send(sign_in(keys)?)
        }
        other => other,
    };
    read_reply(reply)
}

/// The game port of a listed session, from whichever of its two fields has one.
fn session_port(attributes: &Value) -> Option<u16> {
    let bound = || {
        attributes["ADDRESSBOUND_s"]
            .as_str()?
            .trim()
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|addr| addr.port())
    };
    let port = &attributes["EOSSERVERPORT_l"];
    port.as_u64()
        .or_else(|| port.as_str()?.trim().parse().ok())
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
        .or_else(bound)
        .filter(|port| *port > 0)
}

/// Comparable sessions and the total number of rows that `keep` keeps. A missing list differs from an empty one,
/// and an unreadable row might be the server this lookup was looking for.
fn session_list(reply: &Value, keep: impl Fn(&Value) -> bool) -> Option<(Vec<(String, u16)>, usize)> {
    let list: Vec<&Value> = reply["sessions"].as_array()?.iter().filter(|session| keep(session)).collect();
    let comparable = list.iter().filter_map(|session| place(session)).collect();
    Some((comparable, list.len()))
}

/// The address and game port of a listed session.
fn place(session: &Value) -> Option<(String, u16)> {
    let attrs = &session["attributes"];
    let addr: IpAddr = attrs["ADDRESS_s"].as_str()?.trim().parse().ok()?;
    if addr.is_unspecified() {
        return None;
    }
    Some((addr.to_string(), session_port(attrs)?))
}

fn is_at((ip, at): &(String, u16), addresses: &[String], port: u16) -> bool {
    let ip = ip.parse::<IpAddr>();
    *at == port && ip.is_ok_and(|ip| addresses.iter().any(|a| a.trim().parse() == Ok(ip)))
}

fn sessions(reply: &Value) -> Vec<(String, u16)> {
    session_list(reply, |_| true).map_or_else(Vec::new, |(found, _)| found)
}

/// One server to look for: its session name, the addresses it can be at and its game port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub addresses: Vec<String>,
    pub port: u16,
}

/// The page size for `names` distinct names: room for as many sessions per name as one name used to get.
fn page_size(names: usize) -> u32 {
    // Epic answered a 1000-session page on 26 Nov 2026; past that is untested.
    MAX_SESSIONS
        .saturating_mul(u32::try_from(names).unwrap_or(u32::MAX))
        .clamp(MAX_SESSIONS, 1000)
}

/// A reply as long as the page asked for may have left sessions out.
fn page_filled(reply: &Value, page: u32) -> bool {
    reply["sessions"].as_array().is_some_and(|rows| rows.len() >= page as usize)
}

/// What a lookup reply shows for one target. A server found stays found, but not finding it only means "not listed"
/// when the whole list was read: a reply with no session list, or one that filled the page, may be missing it.
/// Epic only sends rows whose name matched, so with one name asked a row without one is still that name's;
/// with several it can't be told whose.
fn read_listing(reply: &Value, target: &Target, only_name: bool, page: u32) -> Listing {
    let named = |session: &Value| {
        session["attributes"]["CUSTOMSERVERNAME_s"]
            .as_str()
            .map_or(only_name, |name| name == target.name)
    };
    let Some((found, count)) = session_list(reply, named) else {
        return Listing {
            presence: Presence::Unknown("Epic's reply had no list of servers".to_string()),
            others: Vec::new(),
            map: None,
        };
    };
    let mut listing = classify(&found, &target.addresses, target.port);
    let rows = reply["sessions"].as_array().into_iter().flatten();
    let mut maps = rows
        .filter(|row| named(row) && place(row).is_some_and(|at| is_at(&at, &target.addresses, target.port)))
        // An earlier run's session can linger, so two that differ say nothing.
        .map(|row| row["attributes"]["MAPNAME_s"].as_str().map(str::trim));
    listing.map = maps
        .next()
        .flatten()
        .filter(|map| maps.all(|other| other == Some(map)))
        .map(str::to_owned);
    if listing.presence == Presence::Missing {
        let nameless = !only_name
            && reply["sessions"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["attributes"]["CUSTOMSERVERNAME_s"].as_str().is_none()));
        if found.len() < count || nameless {
            listing.presence = Presence::Unknown("Some of Epic's server addresses or ports couldn't be read".to_string());
        } else if page_filled(reply, page) {
            let names = if only_name { "this name" } else { "these names" };
            listing.presence = Presence::Unknown(format!("Epic has {page} or more servers with {names}, more than were read"));
        }
    }
    listing
}

/// A session at one of this server's addresses and its port is this server. Any other is a clash.
fn classify(found: &[(String, u16)], addresses: &[String], port: u16) -> Listing {
    let ours = |session: &(String, u16)| is_at(session, addresses, port);
    let listed = found.iter().any(ours);
    Listing {
        presence: if listed { Presence::Listed } else { Presence::Missing },
        others: found.iter().filter(|session| !ours(session)).cloned().collect(),
        map: None,
    }
}

/// The one request that asks for every name at once, and its page size. `ANY_OF` matches names exactly, as
/// `EQUAL` does (checked against Epic on 26 Nov 2026); a misspelt op such as `ANYOF` silently matches nothing.
fn listings_request(names: &[&str]) -> (Value, u32) {
    let page = page_size(names.len());
    (
        json!({ "criteria": [{ "key": "attributes.CUSTOMSERVERNAME_s", "op": "ANY_OF", "value": names }], "maxResults": page }),
        page,
    )
}

/// Looks every target up in the public list with one request, in the order given.
pub fn listings(keys: &Keys, targets: &[Target]) -> Vec<Listing> {
    listings_by(targets, &|body| {
        post(keys, &format!("{API}/wildcard/matchmaking/v1/{}/filter", keys.deployment), body)
    })
}

/// As `listings`, sending each request body through `send`.
fn listings_by(targets: &[Target], send: &dyn Fn(&Value) -> Result<Value, String>) -> Vec<Listing> {
    let unknown = |why: &str| Listing {
        presence: Presence::Unknown(why.to_string()),
        others: Vec::new(),
        map: None,
    };
    let has_ip = |t: &Target| t.addresses.iter().any(|s| s.trim().parse::<IpAddr>().is_ok());
    let mut names: Vec<&str> = targets.iter().filter(|t| has_ip(t)).map(|t| t.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let reply = (!names.is_empty()).then(|| {
        let (body, page) = listings_request(&names);
        send(&body).map(|reply| (reply, page))
    });
    let mut found: Vec<Listing> = targets
        .iter()
        .map(|target| match &reply {
            _ if !has_ip(target) => unknown("this PC's public address isn't known yet"),
            Some(Ok((reply, page))) => read_listing(reply, target, names.len() == 1, *page),
            Some(Err(why)) => unknown(why),
            None => unknown("this PC's public address isn't known yet"),
        })
        .collect();
    if let Some(Ok((reply, page))) = &reply {
        if names.len() > 1 && page_filled(reply, *page) {
            // A crowded name filled the shared page and may have pushed others out. A server found stays found;
            // each name still unsettled is asked once on its own page, as before the lookups were shared.
            let mut unsettled: Vec<&str> = targets
                .iter()
                .zip(&found)
                .filter(|(t, l)| has_ip(t) && l.presence != Presence::Listed)
                .map(|(t, _)| t.name.as_str())
                .collect();
            unsettled.sort_unstable();
            unsettled.dedup();
            for name in unsettled {
                let alone: Vec<usize> = (0..targets.len())
                    .filter(|&i| targets[i].name == name && found[i].presence != Presence::Listed)
                    .collect();
                let asked: Vec<Target> = alone.iter().map(|&i| targets[i].clone()).collect();
                for (i, listing) in alone.into_iter().zip(listings_by(&asked, send)) {
                    found[i] = listing;
                }
            }
        }
    }
    found
}

/// ARK's list always has servers in it, so an empty one means these details read some other list.
fn list_answer(found: &[(String, u16)]) -> Result<String, String> {
    if found.is_empty() {
        return Err("Epic accepted these details, but the list they read is empty, so it isn't ARK's".to_string());
    }
    Ok("These details can read ARK's server list".to_string())
}

/// Signs in, then looks for any server at all, as a sign-in alone doesn't show which list it reads.
pub fn test_keys(keys: &Keys) -> Result<String, String> {
    let body = json!({ "criteria": [{ "key": "attributes.CUSTOMSERVERNAME_s", "op": "CONTAINS", "value": "a" }], "maxResults": 1 });
    list_answer(&sessions(&post(
        keys,
        &format!("{API}/wildcard/matchmaking/v1/{}/filter", keys.deployment),
        &body,
    )?))
}

/// The first display name anywhere in a reply.
fn display_name(value: &Value) -> Option<String> {
    match value {
        Value::Object(fields) => fields
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_string)
            .or_else(|| fields.values().find_map(display_name)),
        Value::Array(items) => items.iter().find_map(display_name),
        _ => None,
    }
}

/// What Epic calls a player. `None` means they have no name there.
pub fn player_name(keys: &Keys, id: &str) -> Result<Option<String>, String> {
    let id = id.trim();
    if id.len() != PLAYER_ID_LENGTH || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(None);
    }
    post(
        keys,
        &format!("{API}/user/v9/product-users/search"),
        &json!({ "productUserIds": [id] }),
    )
    .map(|reply| display_name(&reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply read for one name, as a single server's check reads it.
    fn one(reply: &Value, addresses: &[String], port: u16) -> Listing {
        read_listing(
            reply,
            &Target {
                name: "Mine".into(),
                addresses: addresses.to_vec(),
                port,
            },
            true,
            MAX_SESSIONS,
        )
    }

    fn row(name: &str, ip: &str, port: u16) -> Value {
        json!({ "attributes": { "CUSTOMSERVERNAME_s": name, "ADDRESS_s": ip, "EOSSERVERPORT_l": port } })
    }

    #[test]
    fn one_request_asks_for_every_name_exactly() {
        let (body, page) = listings_request(&["Ark A", "Ark B"]);
        assert_eq!(body["criteria"][0]["op"], "ANY_OF", "ANYOF matches nothing on Epic");
        assert_eq!(body["criteria"][0]["value"], json!(["Ark A", "Ark B"]));
        assert_eq!(
            (body["maxResults"].as_u64(), page),
            (Some(100), 100),
            "each name keeps the room one name had"
        );
        assert_eq!(page_size(1), MAX_SESSIONS);
        assert_eq!(page_size(11), 550);
        assert_eq!(page_size(40), 1000, "Epic's largest page that was tried");
        assert_eq!(page_size(usize::MAX), 1000, "huge counts saturate instead of overflowing");
    }

    #[test]
    fn unparseable_target_addresses_stay_unknown_not_missing() {
        let found = listings_by(
            &[Target {
                name: "Ark A".into(),
                addresses: vec!["not-an-ip".into()],
                port: 7777,
            }],
            &|_| panic!("must not query Epic when no valid address is known"),
        );
        assert!(matches!(found[0].presence, Presence::Unknown(_)));
    }

    #[test]
    fn a_shared_reply_answers_each_server_by_its_own_name() {
        let ip = vec!["203.0.113.9".to_string()];
        let target = |name: &str, port| Target {
            name: name.into(),
            addresses: ip.clone(),
            port,
        };
        let reply = json!({ "sessions": [row("Ark A", "203.0.113.9", 7777), row("Ark B", "198.51.100.1", 7779), row("Ark C", "203.0.113.9", 7781)] });
        assert_eq!(
            read_listing(&reply, &target("Ark A", 7777), false, 150),
            Listing {
                presence: Presence::Listed,
                others: vec![],
                map: None,
            }
        );
        // Ark B's name is used elsewhere, and its own session isn't there.
        assert_eq!(
            read_listing(&reply, &target("Ark B", 7779), false, 150),
            Listing {
                presence: Presence::Missing,
                others: vec![("198.51.100.1".into(), 7779)],
                map: None,
            }
        );
        // Another of this PC's servers at the same port under another name isn't this one.
        assert_eq!(read_listing(&reply, &target("Ark D", 7781), false, 150).presence, Presence::Missing);
        assert_eq!(
            read_listing(&reply, &target("ark a", 7777), false, 150).presence,
            Presence::Missing,
            "Epic's names match exactly"
        );
    }

    #[test]
    fn a_full_shared_page_leaves_every_missing_server_unknown() {
        let ip = vec!["203.0.113.9".to_string()];
        let rows: Vec<Value> = (0..100).map(|_| row("Ark B", "198.51.100.1", 7777)).collect();
        let reply = json!({ "sessions": rows });
        let a = Target {
            name: "Ark A".into(),
            addresses: ip.clone(),
            port: 7777,
        };
        assert!(
            matches!(read_listing(&reply, &a, false, 100).presence, Presence::Unknown(_)),
            "Ark A's row may be past the page"
        );
        assert_eq!(read_listing(&reply, &a, false, 200).presence, Presence::Missing);
        assert!(
            page_filled(&reply, 100) && !page_filled(&reply, 101) && !page_filled(&json!({}), 1),
            "a full shared page sends each name on its own"
        );
        // With several names a row without one can't be told whose, so it can't prove a server missing.
        let nameless = json!({ "sessions": [{ "attributes": { "ADDRESS_s": "203.0.113.9", "EOSSERVERPORT_l": 7777 } }] });
        assert!(matches!(read_listing(&nameless, &a, false, 100).presence, Presence::Unknown(_)));
        assert_eq!(read_listing(&nameless, &a, true, 100).presence, Presence::Listed);
    }

    #[test]
    fn a_full_shared_page_keeps_what_it_found_and_asks_each_unsettled_name_once() {
        let ip = vec!["203.0.113.9".to_string()];
        let target = |name: &str, port| Target {
            name: name.into(),
            addresses: ip.clone(),
            port,
        };
        // Ark A is found on the shared page; Ark B's name is crowded; two profiles share the name Ark C.
        let targets = [
            target("Ark A", 7777),
            target("Ark B", 7779),
            target("Ark C", 7781),
            target("Ark C", 7783),
        ];
        let sent = std::cell::RefCell::new(Vec::new());
        let send = |body: &Value| -> Result<Value, String> {
            let names: Vec<String> = serde_json::from_value(body["criteria"][0]["value"].clone()).unwrap();
            sent.borrow_mut().push(names.clone());
            Ok(match names.as_slice() {
                [only] if only == "Ark C" => json!({ "sessions": [row("Ark C", "203.0.113.9", 7781)] }),
                [_] => json!({ "sessions": [] }),
                _ => {
                    let mut rows: Vec<Value> = (0..149).map(|_| row("Ark B", "198.51.100.1", 7779)).collect();
                    rows.push(row("Ark A", "203.0.113.9", 7777));
                    json!({ "sessions": rows })
                }
            })
        };
        let found = listings_by(&targets, &send);
        let presence: Vec<&Presence> = found.iter().map(|listing| &listing.presence).collect();
        assert_eq!(
            presence,
            [&Presence::Listed, &Presence::Missing, &Presence::Listed, &Presence::Missing]
        );
        assert_eq!(
            *sent.borrow(),
            [vec!["Ark A", "Ark B", "Ark C"], vec!["Ark B"], vec!["Ark C"]],
            "Ark A isn't asked again, Ark C only once"
        );
        let quiet = listings_by(&targets[..2], &|_| Ok(json!({ "sessions": [row("Ark A", "203.0.113.9", 7777)] })));
        assert_eq!(quiet[0].presence, Presence::Listed, "a short page needs nothing more");
    }

    #[test]
    fn servers_without_a_public_address_are_not_asked_about() {
        let keys = Keys {
            client: String::new(),
            secret: String::new(),
            deployment: String::new(),
        };
        let found = listings(
            &keys,
            &[Target {
                name: "Ark A".into(),
                addresses: Vec::new(),
                port: 7777,
            }],
        );
        assert_eq!(
            found,
            [Listing {
                presence: Presence::Unknown("this PC's public address isn't known yet".into()),
                others: vec![],
                map: None,
            }]
        );
    }

    #[test]
    #[ignore = "contacts Epic's public ARK service"]
    fn public_eos_connection_reads_ark_list() {
        let keys = crate::config::Config::default().eos_keys().expect("built-in connection");
        let answer = test_keys(&keys);
        assert!(answer.is_ok(), "{answer:?}");
        let name = player_name(&keys, "00000000000000000000000000000000");
        assert!(name.is_ok(), "{name:?}");
        // Two real servers looked up with the one shared request are each found at their own address.
        let body = json!({ "criteria": [{ "key": "attributes.CUSTOMSERVERNAME_s", "op": "CONTAINS", "value": "PvE" }], "maxResults": 20 });
        let reply = post(&keys, &format!("{API}/wildcard/matchmaking/v1/{}/filter", keys.deployment), &body).unwrap();
        let mut targets: Vec<Target> = reply["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|session| {
                let attrs = &session["attributes"];
                let address: IpAddr = attrs["ADDRESS_s"]
                    .as_str()?
                    .trim()
                    .parse()
                    .ok()
                    .filter(|ip: &IpAddr| !ip.is_unspecified())?;
                Some(Target {
                    name: attrs["CUSTOMSERVERNAME_s"].as_str()?.to_string(),
                    addresses: vec![address.to_string()],
                    port: session_port(attrs)?,
                })
            })
            .collect();
        targets.sort_by(|a, b| a.name.cmp(&b.name));
        targets.dedup_by(|a, b| a.name == b.name);
        targets.truncate(2);
        assert_eq!(targets.len(), 2);
        let found = listings(&keys, &targets);
        assert!(found.iter().all(|listing| listing.presence == Presence::Listed), "{found:?}");
    }

    #[test]
    fn redirects_cannot_supply_tokens_or_session_results() {
        let reply = |status| {
            Ok(ureq::http::Response::builder()
                .status(status)
                .body(ureq::Body::builder().data(r#"{"access_token":"redirect-token","sessions":[]}"#))
                .unwrap())
        };
        assert_eq!(read_token(reply(200)), Ok("redirect-token".into()));
        assert!(read_token(reply(302)).is_err());
        assert!(read_reply(reply(307)).is_err());
    }

    #[test]
    fn a_rate_limit_is_explained() {
        assert_eq!(explain(&ureq::Error::StatusCode(429)), busy_text());
        let reply = Ok(ureq::http::Response::builder()
            .status(429)
            .body(ureq::Body::builder().data("{}"))
            .unwrap());
        assert_eq!(read_reply(reply), Err(busy_text()));
        assert_eq!(explain(&ureq::Error::StatusCode(500)), "Epic answered with error 500");
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(to_base64(b"admin:secret"), "YWRtaW46c2VjcmV0");
        assert_eq!(to_base64(b"hi"), "aGk=");
        assert_eq!(to_base64(b"a"), "YQ==");
        assert_eq!(to_base64(b""), "");
    }

    #[test]
    fn the_running_map_is_only_read_from_this_servers_own_session() {
        // As Epic sends them: no EOSSERVERPORT_l, and a bound address that is a local one.
        let session = |name: &str, ip: &str, bound: &str, map: Value| json!({ "attributes": { "CUSTOMSERVERNAME_s": name, "ADDRESS_s": ip, "ADDRESSBOUND_s": bound, "MAPNAME_s": map, "FRIENDLYMAPNAME_s": "Lost Colony" } });
        let read = |rows: Vec<Value>| {
            let target = Target {
                name: "Mine".into(),
                addresses: vec!["203.0.113.9".into()],
                port: 7777,
            };
            let found = read_listing(&json!({ "sessions": rows }), &target, false, 150);
            (found.presence, found.map)
        };
        let mine = |map: Value| session("Mine", "203.0.113.9", "127.0.0.1:7777", map);
        assert_eq!(
            read(vec![
                session("Mine", "198.51.100.1", "10.0.0.2:7777", json!("Ragnarok_WP")),
                session("Mine", "203.0.113.9", "127.0.0.1:7787", json!("Ragnarok_WP")),
                session("Other", "203.0.113.9", "127.0.0.1:7777", json!("Ragnarok_WP")),
                mine(json!("TheIsland_WP")),
            ]),
            (Presence::Listed, Some("TheIsland_WP".into()))
        );
        assert_eq!(read(vec![mine(Value::Null)]), (Presence::Listed, None));
        let twice = vec![mine(json!("TheIsland_WP")), mine(json!("Ragnarok_WP"))];
        assert_eq!(read(twice), (Presence::Listed, None), "an earlier run's session is still there");
        assert_eq!(
            read(vec![session("Mine", "198.51.100.1", "10.0.0.2:7777", json!("Ragnarok_WP"))]),
            (Presence::Missing, None)
        );
    }

    #[test]
    fn sessions_give_their_address_and_port() {
        let reply = json!({ "sessions": [
            { "attributes": { "ADDRESS_s": " 203.0.113.9 ", "EOSSERVERPORT_l": 7777 } },
            { "attributes": { "ADDRESS_s": "203.0.113.9", "ADDRESSBOUND_s": "0.0.0.0:7779" } },
            { "attributes": { "ADDRESS_s": "198.51.100.1", "EOSSERVERPORT_l": 0, "ADDRESSBOUND_s": "bad" } },
        ] });
        assert_eq!(
            sessions(&reply),
            [("203.0.113.9".to_string(), 7777), ("203.0.113.9".to_string(), 7779)]
        );
        assert!(sessions(&json!({})).is_empty());
    }

    #[test]
    fn session_ports_accept_strings_and_fall_back_only_when_invalid() {
        for (value, expected) in [
            (json!(7777), 7777),
            (json!(" 7777 "), 7777),
            (json!(65535), 65535),
            (json!("65535"), 65535),
        ] {
            assert_eq!(
                session_port(&json!({ "EOSSERVERPORT_l": value, "ADDRESSBOUND_s": "0.0.0.0:7779" })),
                Some(expected)
            );
        }
        for value in [
            json!(null),
            json!(0),
            json!(-1),
            json!(65536),
            json!("65536"),
            json!("bad"),
            json!(true),
        ] {
            assert_eq!(
                session_port(&json!({ "EOSSERVERPORT_l": value, "ADDRESSBOUND_s": "[::]:7779" })),
                Some(7779)
            );
        }
        for bound in ["0.0.0.0:0", "[::]:65536", "0.0.0.0:-1", "bad", "0.0.0.0:"] {
            assert_eq!(session_port(&json!({ "ADDRESSBOUND_s": bound })), None);
        }
    }

    #[test]
    fn a_session_is_ours_only_at_our_address_and_port() {
        let ours = vec!["203.0.113.9".to_string()];
        let found = |ip: &str, port| vec![(ip.to_string(), port)];
        assert_eq!(
            classify(&found("203.0.113.9", 7777), &ours, 7777),
            Listing {
                presence: Presence::Listed,
                others: vec![],
                map: None,
            }
        );
        assert_eq!(
            classify(&[], &ours, 7777),
            Listing {
                presence: Presence::Missing,
                others: vec![],
                map: None,
            }
        );
        assert_eq!(
            classify(&found("203.0.113.9", 7779), &ours, 7777),
            Listing {
                presence: Presence::Missing,
                others: found("203.0.113.9", 7779),
                map: None,
            },
            "another port is another server"
        );
        let both = [found("203.0.113.9", 7777), found("198.51.100.1", 7777)].concat();
        assert_eq!(
            classify(&both, &ours, 7777),
            Listing {
                presence: Presence::Listed,
                others: found("198.51.100.1", 7777),
                map: None,
            }
        );
    }

    #[test]
    fn an_unread_or_full_session_list_is_unknown_not_missing() {
        let ours = vec!["203.0.113.9".to_string()];
        let unknown = |listing: Listing| matches!(listing.presence, Presence::Unknown(_));
        assert!(unknown(one(&json!({}), &ours, 7777)), "no sessions array");
        assert!(unknown(one(&json!({ "sessions": null }), &ours, 7777)));
        assert_eq!(
            one(&json!({ "sessions": [] }), &ours, 7777).presence,
            Presence::Missing,
            "a real empty list"
        );
        let other = json!({ "attributes": { "ADDRESS_s": "198.51.100.1", "EOSSERVERPORT_l": 7777 } });
        let full: Vec<_> = (0..MAX_SESSIONS).map(|_| other.clone()).collect();
        let reply = json!({ "sessions": full });
        let listing = one(&reply, &ours, 7777);
        assert!(
            matches!(listing.presence, Presence::Unknown(_)),
            "a full page may have left this server out"
        );
        assert_eq!(listing.others.len(), MAX_SESSIONS as usize);
        let mut with_ours = full.clone();
        with_ours[7] = json!({ "attributes": { "ADDRESS_s": "203.0.113.9", "EOSSERVERPORT_l": 7777 } });
        assert_eq!(
            one(&json!({ "sessions": with_ours }), &ours, 7777).presence,
            Presence::Listed,
            "a match is kept"
        );
        let short = json!({ "sessions": &full[..3] });
        assert_eq!(one(&short, &ours, 7777).presence, Presence::Missing);
    }

    #[test]
    fn malformed_rows_cannot_establish_absence_or_hide_a_valid_match() {
        let addresses = ["203.0.113.9".to_string()];
        let bad = json!({ "attributes": { "ADDRESS_s": "unreadable", "EOSSERVERPORT_l": 7777 } });
        let no_port = json!({ "attributes": { "ADDRESS_s": "203.0.113.9" } });
        let reply = json!({ "sessions": [bad, no_port] });
        let listing = one(&reply, &addresses, 7777);
        assert!(matches!(listing.presence, Presence::Unknown(_)) && listing.others.is_empty());
        let mixed = json!({ "sessions": [bad, { "attributes": { "ADDRESS_s": "203.0.113.9", "EOSSERVERPORT_l": 7777 } }] });
        assert_eq!(one(&mixed, &addresses, 7777).presence, Presence::Listed);
    }

    #[test]
    fn details_that_read_an_empty_list_are_not_arks() {
        assert!(list_answer(&[]).is_err());
        assert!(list_answer(&[("203.0.113.9".to_string(), 7777)]).is_ok());
    }

    #[test]
    fn names_are_found_wherever_the_reply_puts_them() {
        assert_eq!(
            display_name(&json!({ "a": { "accounts": [{ "displayName": "" }, { "displayName": "Rex" }] } })).as_deref(),
            Some("Rex")
        );
        assert_eq!(display_name(&json!({ "users": [] })), None);
    }

    #[test]
    fn only_a_real_player_id_is_sent() {
        let keys = Keys {
            client: String::new(),
            secret: String::new(),
            deployment: String::new(),
        };
        assert_eq!(player_name(&keys, "not-an-id"), Ok(None));
        assert!(
            new_token(&Keys {
                deployment: "a/../b".into(),
                ..keys
            })
            .is_err(),
            "it goes into a web address"
        );
    }
}
