//! Community guide. Only approved fields cross the rendering boundary.
use super::*;
use crate::{
    dynamic,
    engine::Live,
    mods,
    ui::dialogs::{finished_pick, start_pick},
};
use std::{collections::BTreeMap, net::Ipv4Addr, path::PathBuf, sync::Arc};

pub(super) use crate::web::calendar::RATES;
const MODES: [&str; 3] = ["Mode unavailable", "PvE", "PvP"];

#[derive(Default, Clone)]
struct Choice {
    name: String,
    mode: usize,
    address: String,
    include: bool,
}

#[derive(Default, Clone)]
struct Draft {
    maps: BTreeMap<String, Choice>,
    mods: bool,
    events: bool,
    rates: [bool; 5],
    unknown: bool,
    rules: String,
    joining: String,
    format: usize,
    preview: Option<Arc<Output>>,
    approved: bool,
    saving: Option<(Arc<Output>, usize)>,
    path: Option<PathBuf>,
}

#[derive(PartialEq, Default)]
struct PublicMap {
    name: String,
    map: String,
    mode: Option<&'static str>,
    address: Option<String>,
    rates: Vec<(&'static str, Option<f64>)>,
    events: Vec<String>,
    mods: Vec<u64>,
}

#[derive(PartialEq, Default)]
struct Guide {
    connected: bool,
    maps: Vec<PublicMap>,
    rules: String,
    joining: String,
    show_missing: bool,
}

struct Output {
    guide: Guide,
    made: DateTime<Local>,
    markdown: String,
    html: String,
    discord: Vec<String>,
}

// Addresses have their own reviewed field. Reject credentials, network links,
// machine paths and common player ID shapes even inside pasted prose.
fn suspect(value: &str) -> bool {
    if value.chars().any(|c| {
        (c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    }) {
        return true;
    }
    let lower = value.to_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    [
        "password",
        "passwd",
        "webhook",
        "api_key",
        "apikey",
        "api-key",
        "authorization",
        "authkey",
        "accesskey",
        "x-api-key",
        "ghp_",
        "github_pat_",
        "token=",
        "token:",
        "token ",
        "bearer ",
        "rcon",
        "secret=",
        "secret:",
        "pwd=",
        "://",
        "file:",
        "\\",
        "/home/",
        "/users/",
        "/mnt/",
        "/srv/",
        "localhost",
        "-mods=",
        "-clusterid",
        "?port=",
        "-port=",
        "discord.com/api",
        "discordapp.com/api",
    ]
    .iter()
    .any(|word| lower.contains(word) || compact.contains(word))
        || lower.split(|c: char| !c.is_ascii_hexdigit()).any(|s| s.len() >= 24)
        || compact.split(|c: char| !c.is_ascii_digit()).any(|s| s.len() >= 15)
        || compact
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .any(|s| s.trim_matches('.').parse::<Ipv4Addr>().is_ok())
        || lower.split_whitespace().any(|word| {
            let token = word.trim_matches(|c: char| matches!(c, ',' | '.' | '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\''));
            let host = token.split([':', '/']).next().unwrap_or_default();
            (token.starts_with("eyj") && token.matches('.').count() == 2)
                || token.starts_with('/')
                || token.contains(":/")
                || token.contains("::")
                || token.parse::<std::net::Ipv6Addr>().is_ok()
                || token.starts_with('-') && token.contains('=')
                || host
                    .rsplit_once('.')
                    .is_some_and(|(name, suffix)| !name.is_empty() && suffix.len() >= 2 && suffix.bytes().all(|b| b.is_ascii_alphabetic()))
        })
}

fn public_address(host: &str, port: u16) -> Option<String> {
    let host = host.trim();
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        if ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_multicast()
            || ip.is_documentation()
            || ip.octets()[0] == 0
            || ip.octets()[0] >= 240
            || matches!(ip.octets(), [198, 18 | 19, ..] | [192, 0, 0, _] | [192, 88, 99, _])
            || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
        {
            return None;
        }
    } else if host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        || !host.rsplit('.').next()?.bytes().all(|c| c.is_ascii_alphabetic())
        || ["local", "internal", "lan", "localhost", "home", "arpa", "invalid", "onion", "test"]
            .contains(&host.rsplit('.').next()?.to_ascii_lowercase().as_str())
        || host.split('.').any(suspect)
    {
        return None;
    }
    (port != 0).then(|| format!("{host}:{port}"))
}

use crate::web::calendar::delivered;

fn contains_credential(config: &crate::config::Config, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    let matches = |secret: &String| {
        let secret = secret.trim();
        if secret.is_empty() {
            return false;
        }
        let secret = secret.to_lowercase();
        if secret.len() < 4 {
            return lower.split(|c: char| !c.is_alphanumeric()).any(|word| word == secret);
        }
        lower.contains(&secret) || compact.contains(&secret)
    };
    [
        &config.curseforge_key,
        &config.discord_token,
        &config.eos_client_secret,
        &config.web_password,
    ]
    .into_iter()
    .chain(config.api_keys.iter().map(|key| &key.key))
    .chain(config.hooks.iter().map(|hook| &hook.url))
    .chain(config.rcon_profiles.iter().map(|rcon| &rcon.password))
    .chain(
        config
            .servers
            .iter()
            .flat_map(|s| [&s.rcon_password, &s.server_password, &s.webhook_url, &s.multihome_ip]),
    )
    .any(matches)
}

fn collect(draft: &Draft, config: &crate::config::Config, live: &[Live], now: DateTime<Local>) -> Result<Guide, &'static str> {
    let reject = |text: &str| suspect(text) || contains_credential(config, text);
    let warning = "Remove possible credentials, network addresses, file paths or player IDs from public text before exporting.";
    if reject(&draft.rules) || reject(&draft.joining) {
        return Err(warning);
    }
    let mut guide = Guide {
        connected: false,
        rules: draft.rules.clone(),
        joining: draft.joining.clone(),
        show_missing: draft.unknown,
        maps: Vec::new(),
    };
    for (i, s) in config.servers.iter().enumerate() {
        let Some(choice) = draft.maps.get(&s.endpoint) else { continue };
        if choice.name.trim().is_empty() {
            return Err("Enter a public name for each selected map.");
        }
        if reject(&choice.name) || crate::web::calendar::public_map(s).is_none() || reject(&s.map) {
            return Err(warning);
        }
        let mut map = PublicMap {
            name: choice.name.trim().to_string(),
            map: s.map.clone(),
            mode: (choice.mode != 0).then(|| MODES[choice.mode]),
            ..Default::default()
        };
        if choice.include {
            if config.hide_public_ip
                || contains_credential(config, &choice.address)
                || s.port == s.rcon_port
                || live
                    .get(i)
                    .and_then(Live::active_binds)
                    .is_some_and(|run| run.port != s.port || run.rcon_port == s.port)
            {
                return Err(
                    "Check address masking and verify that the game port matches the running server and differs from its console port.",
                );
            }
            map.address = Some(public_address(&choice.address, s.port).ok_or("Enter a public IPv4 address or DNS name without a port.")?);
        }
        for ((label, key), enabled) in RATES.into_iter().zip(draft.rates) {
            if enabled {
                let value = delivered(live.get(i), key);
                if value.is_some() || draft.unknown {
                    map.rates.push((label, value));
                }
            }
        }
        if draft.events {
            let known = events::defaults();
            for (start, end, event) in planner::seasons(s, now) {
                let from = if start == now {
                    "In season".to_string()
                } else {
                    start.format("%Y-%m-%d %H:%M %:z").to_string()
                };
                map.events.push(format!(
                    "{}, {} until {} (planned, applies on launch)",
                    crate::web::calendar::public_event(&known, event),
                    from,
                    end.format("%Y-%m-%d %H:%M %:z")
                ));
            }
        }
        // Profile names and INI bodies may contain operator-only notes. Expose
        // only the transition instant. A later delivery confirms actual values.
        if draft.rates.contains(&true) && s.dynamic_enabled {
            if let Some(change) = dynamic::next_change(s, now).filter(|at| *at < planner::week_end(now)) {
                map.events.push(format!(
                    "Next planned live settings change at {}. New rates await confirmation.",
                    change.format("%Y-%m-%d %H:%M %:z")
                ));
            }
        }
        if draft.mods {
            // Use the same enabled, passive and yearly IDs as launch. Never
            // carry command text, private mod names or development IDs forward.
            map.mods = crate::web::calendar::public_mods(s);
        }
        guide.maps.push(map);
    }
    if guide.maps.is_empty() || guide.maps.len() != draft.maps.len() {
        return Err("Select one or more available maps.");
    }
    Ok(guide)
}

fn collect_connected(draft: &Draft, saved: &connected::Snapshot) -> Result<Guide, &'static str> {
    let warning = "Remove possible credentials, network addresses, file paths or player IDs before exporting.";
    if suspect(&draft.rules) || suspect(&draft.joining) {
        return Err(warning);
    }
    let mut guide = Guide {
        connected: true,
        rules: draft.rules.clone(),
        joining: draft.joining.clone(),
        show_missing: draft.unknown,
        maps: vec![],
    };
    for server in &saved.maps {
        let Some(choice) = draft.maps.get(&server.id) else { continue };
        if choice.name.trim().is_empty() {
            return Err("Enter a public name for each selected map.");
        }
        if choice.include
            || suspect(&choice.name)
            || !server.public_map
            || server.map.is_empty()
            || server.map.len() > 96
            || suspect(&server.map)
            || !server.map.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(warning);
        }
        let mut map = PublicMap {
            name: choice.name.trim().into(),
            map: server.map.clone(),
            mode: (choice.mode != 0).then(|| MODES[choice.mode]),
            ..Default::default()
        };
        if draft.mods {
            map.mods = server
                .mods
                .clone()
                .ok_or("This host did not supply a complete mod list. Uncheck public mod links.")?;
        }
        if draft.events {
            let (now, _) = saved.clock.as_ref().ok_or("Host clock unavailable. Uncheck yearly events.")?;
            let rules = server
                .events
                .as_deref()
                .ok_or("Event settings unavailable. Uncheck yearly events.")?;
            let known = events::defaults();
            for (from, until, event) in planner::season_days(rules, now.date()) {
                let label = crate::web::calendar::public_event(&known, event);
                map.events
                    .push(format!("{label}, {from} until {until} (host dates, planned on launch)"));
            }
        }
        for (((label, _), rate), include) in RATES.into_iter().zip(server.rates).zip(draft.rates) {
            if include && (rate.is_some() || draft.unknown) {
                map.rates.push((label, rate));
            }
        }
        guide.maps.push(map);
    }
    if guide.maps.is_empty() || guide.maps.len() != draft.maps.len() {
        return Err("Select one or more available maps.");
    }
    Ok(guide)
}

fn still_current(app: &App, remote: Option<&connected::Snapshot>, draft: &Draft, output: &Output) -> bool {
    let Some(saved) = remote else {
        if app.on_client() {
            return false;
        }
        let config = app.engine.config();
        let live = app.engine.live();
        return collect(draft, &config, &live, Local::now()).is_ok_and(|guide| guide == output.guide);
    };
    connected::snapshot(app)
        .is_ok_and(|fresh| fresh.scope == saved.scope && collect_connected(draft, &fresh).is_ok_and(|g| g == output.guide))
}

fn html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn markdown(text: &str) -> String {
    let mut safe = String::new();
    for ch in text.chars() {
        if ch.is_ascii_punctuation() && ch != '@' {
            safe.push('\\');
        }
        safe.push(ch);
        if ch == '@' {
            safe.push('\u{200b}');
        }
    }
    safe
}

fn chunks(blocks: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for block in blocks {
        if units > 0 && units + block.encode_utf16().count() > 2000 {
            out.push(std::mem::take(&mut current));
            units = 0;
        }
        for ch in block.chars() {
            if units + ch.len_utf16() > 2000 {
                out.push(std::mem::take(&mut current));
                units = 0;
            }
            current.push(ch);
            units += ch.len_utf16();
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

impl Output {
    fn new(guide: Guide, made: DateTime<Local>) -> Self {
        let stamp = if guide.connected { "exporting computer time" } else { "host time" };
        let date = format!("{} ({stamp})", made.format("%Y-%m-%d %H:%M %:z"));
        let mut blocks = vec![format!("# ASA community guide\nGenerated {date}\n\n")];
        let mut page = format!("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\"><title>ASA community guide</title><style>body{{max-width:48rem;margin:auto;padding:2rem;font:1rem/1.6 system-ui;color:#17364a}}h2{{border-bottom:1px solid #bdcdce}}p{{white-space:pre-wrap;overflow-wrap:anywhere}}a{{color:#156358}}</style><body><h1>ASA community guide</h1><p>Generated {date}</p>");
        for (title, body) in [("Rules", &guide.rules), ("How to join", &guide.joining)] {
            if !body.trim().is_empty() {
                blocks.push(format!("## {title}\n{}\n\n", markdown(body)));
                page.push_str(&format!("<h2>{title}</h2><p>{}</p>", html(body)));
            }
        }
        for map in &guide.maps {
            let location = map_name(&map.map);
            let title = if map.name.eq_ignore_ascii_case(&location) || map.name == map.map {
                location
            } else {
                format!("{} ({location})", map.name)
            };
            blocks.push(format!("## {}\n\n", markdown(&title)));
            page.push_str(&format!("<h2>{}</h2>", html(&title)));
            let mut lines = Vec::new();
            if let Some(mode) = map.mode {
                lines.push(mode.to_string());
            } else if guide.show_missing {
                lines.push(MODES[0].to_string());
            }
            if let Some(address) = &map.address {
                lines.push(format!("Join: {address}"));
            }
            if !map.rates.is_empty() {
                let rates = map
                    .rates
                    .iter()
                    .map(|(key, value)| format!("{key} {}", value.map_or_else(|| "unavailable".into(), |n| format!("{n}×"))))
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("Latest delivered rates (in-game application unverified): {rates}"));
            }
            lines.extend(map.events.iter().cloned());
            for text in lines {
                blocks.push(format!("{}\n\n", markdown(&text)));
                page.push_str(&format!("<p>{}</p>", html(&text)));
            }
            for &id in &map.mods {
                let link = mods::page_link(id, None);
                let item = mods::MarkdownMod {
                    id,
                    name: format!("Mod {id}"),
                    summary: String::new(),
                    link: link.clone(),
                };
                let list = mods::markdown_list(&[item], made);
                if let Some((_, body)) = list.split_once("\n## ") {
                    blocks.push(format!("### {body}"));
                }
                page.push_str(&format!("<p><a href=\"{}\" rel=\"noreferrer\">Mod {id}</a></p>", html(&link)));
            }
        }
        page.push_str("</body></html>");
        Self {
            guide,
            made,
            markdown: blocks.concat(),
            html: page,
            discord: chunks(&blocks),
        }
    }
}

impl Draft {
    fn clear_review(&mut self) {
        self.approved = false;
        self.path = None;
        self.saving = None;
    }

    fn review(&mut self, guide: Guide, now: DateTime<Local>) {
        if self
            .preview
            .as_ref()
            .is_none_or(|old| old.guide != guide || old.made.date_naive() != now.date_naive() || old.made.offset() != now.offset())
        {
            self.clear_review();
            self.preview = Some(Arc::new(Output::new(guide, now)));
        }
    }

    fn finish(&mut self) {
        self.clear_review();
        for choice in self.maps.values_mut() {
            choice.include = false;
            choice.address.clear();
        }
        self.preview = None;
    }
}

pub(super) fn show(app: &mut App, ui: &mut Ui, index: usize) {
    render(app, ui, index, None);
}

pub(super) fn render(app: &mut App, ui: &mut Ui, index: usize, remote: Option<&connected::Snapshot>) {
    if app.on_client() != remote.is_some() {
        return;
    }
    let id = remote.map_or_else(|| egui::Id::unique("host-community-guide"), |saved| saved.scope.with("guide"));
    let (hidden, maps) = if let Some(saved) = remote {
        (
            true,
            saved
                .maps
                .iter()
                .map(|s| (s.id.clone(), format!("{} ({})", s.name, map_name(&s.map)), s.map.clone(), 0))
                .collect::<Vec<_>>(),
        )
    } else {
        let config = app.engine.config();
        (
            config.hide_public_ip,
            config
                .servers
                .iter()
                .map(|s| {
                    (
                        s.endpoint.clone(),
                        format!("{} ({})", s.name, map_name(&s.map)),
                        s.map.clone(),
                        s.port,
                    )
                })
                .collect::<Vec<_>>(),
        )
    };
    let mut draft = ui.ctx().data(|d| d.get_temp::<Draft>(id)).unwrap_or_else(|| {
        let mut d = Draft::default();
        if let Some((endpoint, _, map, _)) = maps.get(index).filter(|_| remote.is_none()) {
            d.maps.insert(
                endpoint.clone(),
                Choice {
                    name: map_name(map),
                    ..Default::default()
                },
            );
        }
        d
    });
    let now = Local::now();
    let key = ("community-guide-destination", id);
    let chosen = finished_pick(ui.ctx(), key);
    draft.maps.retain(|endpoint, _| maps.iter().any(|(e, ..)| e == endpoint));
    card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            card_title(ui, "Community guide");
            pill(ui, "Preview only", LINK);
        });
        ui.colored_label(
            MUTED,
            "Choose the maps players will see and give each a public name. Nothing is posted automatically.",
        );
        if remote.is_some() {
            ui.colored_label(MUTED, "Uses saved host profiles and public mod IDs. Files save to this computer.");
        }
        ui.add_space(4.0);
        for (endpoint, label, map, port) in maps {
            ui.push_id(&endpoint, |ui| {
                let mut enabled = draft.maps.contains_key(&endpoint);
                if crate::ui::theme::tick(ui, &mut enabled, label).changed() {
                    if enabled {
                        draft.maps.insert(
                            endpoint.clone(),
                            Choice {
                                name: map_name(&map),
                                ..Default::default()
                            },
                        );
                    } else {
                        draft.maps.remove(&endpoint);
                    }
                }
                if let Some(c) = draft.maps.get_mut(&endpoint) {
                    ui.indent("public-map-options", |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Public name");
                            ui.add(egui::TextEdit::singleline(&mut c.name).char_limit(96).desired_width(215.));
                            ui.label("Mode");
                            for (i, mode) in MODES.iter().enumerate() {
                                if chip(ui, c.mode == i, if i == 0 { "Unspecified" } else { mode }) {
                                    c.mode = i;
                                }
                            }
                        });
                        if hidden {
                            c.include = false;
                            c.address.clear();
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                crate::ui::theme::tick(ui, &mut c.include, "Include a public join address for this export");
                                if c.include {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut c.address)
                                            .hint_text("Public IP or DNS name")
                                            .char_limit(253),
                                    );
                                    ui.label(format!("Game port {port}"));
                                }
                            });
                        }
                    });
                }
            });
        }
        if hidden {
            ui.colored_label(MUTED, "Address masking is on. Join addresses are excluded.");
        }
    });
    card(ui, |ui| {
        card_title(ui, "Guide contents");
        ui.horizontal_wrapped(|ui| {
            crate::ui::theme::tick(ui, &mut draft.mods, "Public mod links");
            crate::ui::theme::tick(ui, &mut draft.events, "Yearly events this week");
            crate::ui::theme::tick(ui, &mut draft.unknown, "Show unavailable values");
        });
        ui.add_space(3.0);
        ui.colored_label(MUTED, "Rates come from the last download confirmed by a running server.");
        ui.horizontal_wrapped(|ui| {
            for ((label, _), include) in RATES.into_iter().zip(&mut draft.rates) {
                crate::ui::theme::tick(ui, include, label);
            }
        });
        ui.add_space(5.0);
        let width = if ui.available_width() >= 600.0 {
            (ui.available_width() - ui.spacing().item_spacing.x) * 0.5 - 1.0
        } else {
            ui.available_width()
        };
        ui.horizontal_wrapped(|ui| {
            for (title, hint, field) in [
                ("Rules", "Add community rules", &mut draft.rules),
                ("Joining instructions", "Explain how to find the server", &mut draft.joining),
            ] {
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.label(title);
                    ui.add(
                        egui::TextEdit::multiline(field)
                            .hint_text(hint)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY)
                            .char_limit(4000),
                    );
                });
            }
        });
    });
    let selected = if let Some(saved) = remote {
        collect_connected(&draft, saved)
    } else {
        let config = app.engine.config();
        let live = app.engine.live();
        collect(&draft, &config, &live, now)
    };
    match selected {
        Err(message) => {
            draft.clear_review();
            draft.preview = None;
            ui.colored_label(WARN, message);
        }
        Ok(guide) => {
            draft.review(guide, now);
            let output = draft.preview.clone().unwrap();
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    card_title(ui, "Review and export");
                    for (i, label) in ["Discord", "Markdown", "Standalone HTML"].iter().enumerate() {
                        if chip(ui, draft.format == i, label) && draft.format != i {
                            draft.format = i;
                            draft.clear_review();
                        }
                    }
                });
                entry_row(ui, |ui| {
                    if draft.format == 0 {
                        for (i, block) in output.discord.iter().enumerate() {
                            if output.discord.len() > 1 {
                                ui.strong(format!("Message {} of {}", i + 1, output.discord.len()));
                            }
                            ui.label(block);
                        }
                    } else {
                        ui.label(if draft.format == 1 { &output.markdown } else { &output.html });
                    }
                });
                if draft.maps.values().any(|c| c.include) {
                    ui.colored_label(WARN, "Public join addresses are included. Finishing the export clears them.");
                }
                crate::ui::theme::tick(
                    ui,
                    &mut draft.approved,
                    "I reviewed these public fields and any join addresses for this export.",
                );
            });
            if draft.format == 0 {
                for (i, block) in output.discord.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                draft.approved,
                                egui::Button::new(format!("Copy for Discord, {}/{}", i + 1, output.discord.len())),
                            )
                            .clicked()
                        {
                            if !still_current(app, remote, &draft, &output) {
                                draft.finish();
                                app.engine.toast("Host access or data changed. Review the guide again.");
                                return;
                            }
                            ui.ctx().copy_text(block.clone());
                            app.engine.toast(format!("Copied part {} of {}", i + 1, output.discord.len()));
                            if output.discord.len() == 1 {
                                draft.finish();
                            }
                        }
                    });
                }
                if output.discord.len() > 1 && ui.button("Finish copying and clear addresses").clicked() {
                    draft.finish();
                }
            } else {
                let (body, label, ext) = if draft.format == 1 {
                    (&output.markdown, "Markdown", "md")
                } else {
                    (&output.html, "standalone HTML", "html")
                };
                // The exact file contents were shown before approval.
                if ui.add_enabled(draft.approved, egui::Button::new(format!("Save {label}"))).clicked()
                    && start_pick(
                        ui.ctx(),
                        key,
                        Box::new(move || {
                            filtered(picker(), &[(label, &[ext])])
                                .set_file_name(format!("asa-guide.{ext}"))
                                .save_file()
                        }),
                    )
                {
                    draft.saving = Some((output.clone(), draft.format));
                    draft.path = None;
                }
                if let Some(path) = chosen {
                    if draft.approved
                        && draft
                            .saving
                            .as_ref()
                            .is_some_and(|(saved, kind)| *kind == draft.format && Arc::ptr_eq(&output, saved))
                    {
                        if path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                        {
                            draft.path = Some(path);
                        } else {
                            app.engine.toast(format!("Select a .{ext} file"));
                        }
                    } else {
                        app.engine.toast("The preview changed. Review it and choose a file again.");
                    }
                }
                if let Some(path) = draft.path.clone() {
                    ui.label(format!("Save to {}? An existing file will be replaced.", path.display()));
                    if ui
                        .add_enabled(draft.approved, egui::Button::new("Confirm save or replace"))
                        .clicked()
                    {
                        if !still_current(app, remote, &draft, &output) {
                            draft.finish();
                            ui.ctx().data_mut(|d| d.remove::<Draft>(id));
                            app.engine.toast("Host access or data changed. Review the guide again.");
                            return;
                        }
                        let engine = app.engine.clone();
                        let bytes = body.as_bytes().to_vec();
                        std::thread::spawn(move || {
                            engine.toast(
                                crate::config::atomic_write(&path, &bytes)
                                    .map_or_else(|e| format!("Could not save the guide: {e}"), |_| "Guide saved".to_string()),
                            );
                            crate::ui::redraw::wake();
                        });
                        draft.finish();
                    } else if ui.button("Cancel save").clicked() {
                        draft.clear_review();
                    }
                }
            }
        }
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, draft));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_map_heading_uses_one_readable_name_in_each_format() {
        let guide = Guide {
            maps: vec![PublicMap {
                name: "The Island".into(),
                map: "TheIsland_WP".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = Output::new(guide, Local::now());
        for text in [&out.markdown, &out.html, &out.discord.concat()] {
            assert_eq!(text.matches("The Island").count(), 1);
            assert!(!text.contains("_WP"));
        }
    }

    fn choice() -> Draft {
        let mut draft = Draft::default();
        draft.maps.insert(
            "private-endpoint".into(),
            Choice {
                name: "Island".into(),
                mode: 1,
                ..Default::default()
            },
        );
        draft
    }

    #[test]
    fn connected_guide_rechecks_grants_and_rates_before_export() {
        let app = connected::tests::setup();
        let saved = connected::snapshot(&app).unwrap();
        let mut d = Draft {
            mods: true,
            events: true,
            rates: [true; 5],
            ..Default::default()
        };
        d.maps.insert(
            "one".into(),
            Choice {
                name: "Public island".into(),
                ..Default::default()
            },
        );
        let mut saved = saved;
        for event in saved.maps[0].events.as_mut().unwrap() {
            event.name = "Operator memo".into();
        }
        let guide = collect_connected(&d, &saved).unwrap();
        assert!(guide.maps[0].events.iter().any(|s| s.contains("Winter Wonderland")));
        assert!(!guide.maps[0].events.iter().any(|s| s.contains("Operator memo")));
        assert_eq!(guide.maps[0].mods, vec![1]);
        assert_eq!(guide.maps[0].rates, vec![("XP", Some(2.5))]);
        assert_eq!(guide.maps[0].address, None);
        let output = Output::new(guide, Local::now());
        assert!(output.html.contains("exporting computer time") && !output.html.contains("(host time)"));
        assert!(still_current(&app, Some(&saved), &d, &output));
        let shared = &app.client.as_ref().unwrap().session.view;
        crate::remote_host::lock(shared).schedule.profiles.get_mut("one").unwrap().1["deliveredRates"]["XPMultiplier"] =
            serde_json::json!(4.0);
        assert!(!still_current(&app, Some(&saved), &d, &output));
        crate::remote_host::lock(shared).schedule.profiles.clear();
        assert!(!still_current(&app, Some(&saved), &d, &output));
    }

    #[test]
    fn public_fields_only_in_every_format() {
        let now = Local::now();
        let mut d = choice();
        d.rules = "<img src=x onerror=alert(1)> @everyone <@123> *hi*".into();
        d.mods = true;
        let s = Server {
            endpoint: "private-endpoint".into(),
            name: "private-operator".into(),
            rcon_password: "secret-console".into(),
            extra_args: "-NoBattlEye".into(),
            multihome_ip: "10.0.0.1".into(),
            folder: "private-folder".into(),
            mods: vec![1234, 9999, 7890],
            disabled_mods: vec![9999],
            dev_mods: vec![7890],
            ..Default::default()
        };
        let config = crate::config::Config {
            servers: vec![s],
            hide_public_ip: true,
            ..Default::default()
        };
        let g = collect(&d, &config, &[], now).unwrap();
        let out = Output::new(g, now);
        assert!(!out.html.contains("<img"));
        assert!(out.html.contains("&lt;img"));
        assert!(!out.markdown.contains("@everyone"));
        assert!(!out.discord.concat().contains("<@123>"));
        for text in [&out.markdown, &out.html, &out.discord.concat()] {
            for hidden in ["private-", "secret-console", "10.0.0.1", "NoBattlEye", "/9999", "/7890"] {
                assert!(!text.contains(hidden));
            }
            assert!(text.contains("https://www.curseforge.com/projects/1234"));
        }
    }

    #[test]
    fn masked_hosts_and_suspect_text_cannot_enter_the_guide() {
        let mut d = choice();
        let mut config = crate::config::Config {
            servers: vec![Server {
                endpoint: "private-endpoint".into(),
                port: 7777,
                rcon_port: 27020,
                ..Default::default()
            }],
            hide_public_ip: false,
            ..Default::default()
        };
        let now = Local::now();
        for bad in [
            "ServerAdminPassword=abc",
            "https://discord.com/api/webhooks/123",
            "10.1.1.1:27020",
            "10 . 1 . 1 . 1",
            "pass\u{200b}word",
            "Authorization: masked",
            "eyJexample.header.payload",
            "Connect to ark.example.org:7777",
            "2001:db8::1234",
            "0123456789abcdef0123456789abcdef",
            "C:\\ARK\\Saved",
        ] {
            d.joining = bad.into();
            assert!(collect(&d, &config, &[], now).is_err());
        }
        d.joining.clear();
        let c = d.maps.get_mut("private-endpoint").unwrap();
        c.include = true;
        c.address = "ark.example.org".into();
        config.hide_public_ip = true;
        assert!(collect(&d, &config, &[], now).is_err());
        config.hide_public_ip = false;
        let g = collect(&d, &config, &[], now).unwrap();
        assert_eq!(g.maps[0].address.as_deref(), Some("ark.example.org:7777"));
        d.finish();
        assert!(!d.maps["private-endpoint"].include);
        for bad in [
            "10.1.1.1",
            "100.64.1.1",
            "127.0.0.1",
            "ark.host:27020",
            "http://example.org",
            "host.local",
            "host.home.arpa",
            "198.19.15.1",
            "password.example.org",
        ] {
            assert!(public_address(bad, 7777).is_none());
        }
    }

    #[test]
    fn reject_synthetic_credentials_in_prose_and_join_hosts() {
        let mut d = choice();
        let config = crate::config::Config {
            servers: vec![Server {
                endpoint: "private-endpoint".into(),
                server_password: ["Silver", "Thimble"].concat(),
                port: 7777,
                rcon_port: 27020,
                ..Default::default()
            }],
            discord_token: ["Coral", "Grove"].concat(),
            api_keys: vec![crate::config::ApiKey {
                key: ["Dawn", "Gate"].concat(),
                ..Default::default()
            }],
            hide_public_ip: false,
            ..Default::default()
        };
        let now = Local::now();
        for text in ["SILVERthimble", "Join Coral Grove", "dawngate"] {
            d.rules = text.into();
            assert!(collect(&d, &config, &[], now).is_err());
        }
        d.rules.clear();
        let c = d.maps.get_mut("private-endpoint").unwrap();
        c.include = true;
        c.address = "silverthimble.example.org".into();
        assert!(collect(&d, &config, &[], now).is_err());
    }

    #[test]
    fn changed_sources_invalidate_file_selection_and_review() {
        let mut draft = choice();
        let now = Local::now();
        draft.review(Guide::default(), now);
        draft.approved = true;
        draft.path = Some("guide.html".into());
        draft.review(Guide::default(), now);
        assert!(draft.approved);
        draft.review(
            Guide {
                rules: "Updated rules".into(),
                ..Default::default()
            },
            now,
        );
        assert!(!draft.approved && draft.path.is_none());
    }

    #[test]
    fn discord_chunks_prefer_sections_and_keep_unicode_intact() {
        let blocks = vec!["Heading".into(), "🦖".repeat(999), "Rules\n".repeat(800)];
        let parts = chunks(&blocks);
        assert_eq!(parts[0], blocks[0]);
        assert_eq!(parts.concat(), blocks.concat());
        assert!(parts.iter().all(|s| s.encode_utf16().count() <= 2000));
    }
}
