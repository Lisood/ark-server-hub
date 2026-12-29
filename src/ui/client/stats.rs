//! Two read slots per connection. Switching servers or ranges while a request is in flight
//! coalesces the changes into one follow-up, even on a slow host.
use super::{lock, segment, App, Command, Session, READ_AGAIN};
use crate::engine::State;
use crate::history::{Chart, ServerStats, RANGE_NAMES, SAMPLE_EVERY};
use std::sync::Arc;
use std::time::{Duration, Instant};

const OPERATION: &str = "serverStats";
type Answer<T> = Result<Arc<T>, String>;

#[derive(Default)]
pub(super) struct StatsState {
    observed: Option<State>,
    live: Slot<ServerStats>,
    history: Slot<Chart>,
    startup: Slot<StartupReview>,
}

#[derive(Default, serde::Deserialize)]
pub(in crate::ui) struct StartupReview {
    pub lines: Vec<String>,
    pub revision: Option<String>,
}

#[derive(Default)]
struct Slot<T> {
    host: String,
    key: String,
    endpoint: String,
    kind: &'static str,
    pending: Option<Instant>,
    cached: Option<(Instant, Answer<T>)>,
}

impl<T: serde::de::DeserializeOwned> Slot<T> {
    fn read(
        &mut self,
        session: &Session,
        endpoint: &str,
        kind: &'static str,
        interval: Duration,
        valid: impl FnOnce(&T) -> bool,
    ) -> Option<Answer<T>> {
        let reply = {
            let mut view = lock(&session.view);
            let host = view.host_id.as_deref()?;
            if self.key.is_empty() || self.host != host {
                self.host = host.to_owned();
                let source = match kind {
                    "live" | "startup" => kind,
                    _ => "chart",
                };
                self.key = format!("server-stats:{source}:{host}");
                self.pending = None;
                self.cached = None;
            }
            view.reads.remove(&self.key)
        };
        let selected = self.endpoint == endpoint && self.kind == kind;
        if let Some(reply) = reply {
            // Consume the JSON once, outside the worker's lock. Never reuse a late reply for a new selection.
            if self.pending.take().is_some() && selected {
                let decoded = reply.result.and_then(|mut body| {
                    let invalid = || "The host returned invalid server statistics.".to_owned();
                    if body["profileId"].as_str() != Some(endpoint) {
                        return Err(invalid());
                    }
                    let mut data = body.get_mut("data").ok_or_else(invalid)?.take();
                    if kind == "startup" {
                        data = serde_json::json!({"lines": data, "revision": body["emptyStartRevision"]});
                    }
                    let value = serde_json::from_value(data).map_err(|_| invalid())?;
                    valid(&value).then(|| Arc::new(value)).ok_or_else(invalid)
                });
                self.cached = Some((reply.at, decoded));
            }
        }
        if !selected {
            self.cached = None;
        }
        if let Some((at, answer)) = &self.cached {
            if at.elapsed() < interval {
                return Some(answer.clone());
            }
        }
        if let Some(sent) = self.pending {
            if sent.elapsed() >= Duration::from_secs(15) {
                return Some(Err("Still waiting for statistics from the host.".into()));
            }
        } else {
            self.endpoint = endpoint.to_owned();
            self.kind = kind;
            self.pending = Some(Instant::now());
            session.send(Command::Read {
                key: self.key.clone(),
                operation: OPERATION,
                path: format!("/api/host/1/profiles/{}/stats/{kind}", segment(endpoint)),
            });
        }
        // Keep the last reading visible during a normal refresh, but never present old values as live.
        self.cached
            .as_ref()
            .filter(|(at, _)| at.elapsed() < interval * 2)
            .map(|(_, answer)| answer.clone())
    }
}

pub(in crate::ui) fn refresh_interval(state: State) -> Duration {
    if state == State::Stopped {
        Duration::from_secs(20)
    } else {
        READ_AGAIN
    }
}

impl App {
    pub(in crate::ui) fn remote_startup_review(&mut self, endpoint: &str) -> Option<Answer<StartupReview>> {
        let link = self.client.as_mut()?;
        if let Some(reason) = link.read_refusal("startupReview", endpoint) {
            return Some(Err(reason));
        }
        link.stats
            .startup
            .read(&link.session, endpoint, "startup", Duration::from_secs(10), |view| {
                view.revision
                    .as_ref()
                    .is_none_or(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    && view.lines.len() <= 512
                    && view
                        .lines
                        .iter()
                        .all(|line| line.len() <= 1024 && !line.chars().any(char::is_control))
            })
    }

    pub(in crate::ui) fn remote_stats(&mut self, endpoint: &str, state: State) -> Option<Answer<ServerStats>> {
        let link = self.client.as_mut()?;
        if let Some(reason) = link.read_refusal(OPERATION, endpoint) {
            return Some(Err(reason));
        }
        if link.stats.observed.replace(state) != Some(state) {
            // Discard the outstanding answer on a transition, without enqueuing a duplicate.
            link.stats.live.kind = "";
        }
        link.stats
            .live
            .read(&link.session, endpoint, "live", refresh_interval(state), ServerStats::valid)
    }

    pub(in crate::ui) fn remote_chart(&mut self, endpoint: &str, range: usize) -> Option<Answer<Chart>> {
        let link = self.client.as_mut()?;
        if let Some(reason) = link.read_refusal(OPERATION, endpoint) {
            return Some(Err(reason));
        }
        let Some(&kind) = RANGE_NAMES.get(range) else {
            return Some(Err("Choose a supported history range.".into()));
        };
        link.stats
            .history
            .read(&link.session, endpoint, kind, SAMPLE_EVERY, |chart| chart.valid_for(range))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_host::Fetched;
    use crate::ui::client::tests::live_host;
    use serde_json::{json, Value};
    use std::sync::mpsc::Receiver;

    fn request(commands: &Receiver<Command>, suffix: &str) -> String {
        let Command::Read { key, operation, path } = commands.try_recv().unwrap() else {
            panic!("expected statistics read")
        };
        assert_eq!(operation, OPERATION);
        assert_eq!(path, format!("/api/host/1/profiles/{suffix}"));
        key
    }

    fn reply(app: &App, key: String, body: Value) {
        lock(&app.client.as_ref().unwrap().session.view).reads.insert(
            key,
            Fetched {
                at: Instant::now(),
                result: Ok(body),
            },
        );
    }

    #[test]
    fn live_reads_are_bounded_and_validate_the_profile_and_values() {
        let (mut app, commands) = live_host(&[OPERATION], json!({}));
        for _ in 0..10 {
            assert!(app.remote_stats("one", State::Running).is_none());
        }
        let key = request(&commands, "one/stats/live");
        assert!(commands.try_recv().is_err());
        let data = ServerStats {
            state: "Running".into(),
            players: 3,
            ..Default::default()
        };
        reply(&app, key, json!({"profileId":"one","data":data}));
        let first = app.remote_stats("one", State::Running).unwrap().unwrap();
        assert_eq!(first.players, 3);
        assert!(Arc::ptr_eq(&first, &app.remote_stats("one", State::Running).unwrap().unwrap()));
        assert!(commands.try_recv().is_err());
        app.client.as_mut().unwrap().stats.live.cached.as_mut().unwrap().0 -= READ_AGAIN;
        assert!(app.remote_stats("one", State::Running).unwrap().is_ok());
        let key = request(&commands, "one/stats/live");
        reply(&app, key, json!({"profileId":"two","data":data}));
        assert!(app.remote_stats("one", State::Running).unwrap().is_err());
        assert!(app.remote_stats("a/b", State::Running).is_none());
        let key = request(&commands, "a%2Fb/stats/live");
        let invalid = ServerStats { cpu: 101.0, ..data };
        reply(&app, key, json!({"profileId":"a/b","data":invalid}));
        assert!(app.remote_stats("a/b", State::Running).unwrap().is_err());
    }

    #[test]
    fn stopped_servers_wait_longer_but_a_start_refreshes_immediately() {
        let (mut app, commands) = live_host(&[OPERATION], json!({}));
        assert!(app.remote_stats("two", State::Stopped).is_none());
        let key = request(&commands, "two/stats/live");
        let data = ServerStats {
            state: "Stopped".into(),
            ..Default::default()
        };
        reply(&app, key, json!({"profileId":"two","data":data}));
        assert!(app.remote_stats("two", State::Stopped).unwrap().is_ok());
        app.client.as_mut().unwrap().stats.live.cached.as_mut().unwrap().0 -= READ_AGAIN;
        assert!(app.remote_stats("two", State::Stopped).unwrap().is_ok());
        assert!(commands.try_recv().is_err());
        assert!(app.remote_stats("two", State::Starting).is_none());
        request(&commands, "two/stats/live");
    }

    #[test]
    fn a_slow_history_read_coalesces_server_and_range_changes() {
        let (mut app, commands) = live_host(&[OPERATION], json!({}));
        assert!(app.remote_chart("one", 0).is_none());
        let key = request(&commands, "one/stats/1h");
        assert!(app.remote_chart("one", 1).is_none());
        assert!(app.remote_chart("two", 3).is_none());
        assert!(commands.try_recv().is_err());
        reply(&app, key, json!({"profileId":"one","data":null}));
        assert!(app.remote_chart("two", 3).is_none());
        let key = request(&commands, "two/stats/30d");
        let chart = crate::history::History::default()
            .read("two", crate::history::RANGES[3].1, crate::history::CHART_POINTS, 1_800_000_000)
            .unwrap();
        reply(&app, key, json!({"profileId":"two","data":chart}));
        assert_eq!(*app.remote_chart("two", 3).unwrap().unwrap(), chart);
        assert!(app.remote_chart("two", 3).unwrap().is_ok());
        assert!(commands.try_recv().is_err());
        lock(&app.client.as_ref().unwrap().session.view).host_id = Some("replacement".into());
        assert!(app.remote_chart("two", 3).is_none());
        request(&commands, "two/stats/30d");
    }

    #[test]
    fn older_hosts_receive_no_stats_requests() {
        let (mut app, commands) = live_host(&[], json!({}));
        assert!(app.remote_stats("one", State::Running).unwrap().is_err());
        assert!(app.remote_chart("one", 0).unwrap().is_err());
        assert!(commands.try_recv().is_err());
    }
}
