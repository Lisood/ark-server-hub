//! What was found in a server's folder, drawn the same for this PC and for a connected host.
use super::theme::*;
use crate::import::{plain_map, Install, InstallFacts, World, MAPS};
use crate::process::format_bytes;
use eframe::egui::{self, text::LayoutJob, RichText, TextFormat, Ui};

/// Room for the names of the rows. In a narrower window they stand above their values.
const NAMES: f32 = 120.0;
const NARROW: f32 = 420.0;

/// What the owner is asked to look over, and the little they can still change.
#[derive(Clone, Default)]
pub(super) struct ImportReview {
    pub facts: InstallFacts,
    pub notes: Vec<String>,
    /// The name in the Hub, and the one it began as.
    pub name: String,
    suggested: String,
    /// Empty until the files or the owner settle it.
    pub map: String,
    /// The save folder of the world chosen, when that is in another than the server's own.
    pub save: Option<String>,
    pub trust_backups: bool,
    /// The backup folder is what an error asks about, so its tick is brought into view.
    ask_trust: bool,
}

/// Whether this pass is one the owner sees. A pop-up's first only measures, and nothing in it can take the keyboard.
pub(super) fn drawn(ui: &Ui) -> bool {
    !ui.is_sizing_pass() && ui.is_visible()
}

/// Lets a held Enter or Space press only the button it was pressed on. A step can come so soon after the last that the
/// repeats would answer it too, or close it.
pub(super) fn press_once(ctx: &egui::Context) {
    use egui::{Event, Key};
    ctx.input_mut(|i| {
        i.events.retain(|event| {
            !matches!(
                event,
                Event::Key {
                    key: Key::Enter | Key::Space,
                    repeat: true,
                    ..
                }
            )
        });
    });
}

/// A map to choose. An empty one is none chosen yet.
pub(super) fn map_picker(ui: &mut Ui, id: impl std::hash::Hash + std::fmt::Debug, map: &mut String) -> egui::Response {
    world_picker(ui, id, map, &mut None, &[])
}

/// A map to choose from the worlds found first, then every map. `save` is the other save folder a world is in.
fn world_picker(
    ui: &mut Ui,
    id: impl std::hash::Hash + std::fmt::Debug,
    map: &mut String,
    save: &mut Option<String>,
    worlds: &[World],
) -> egui::Response {
    let shown = if map.is_empty() {
        "Choose a map".into()
    } else {
        place(map, save.as_deref())
    };
    let list = egui::ComboBox::from_id_salt(id)
        .selected_text(shown)
        .width(ui.available_width().min(300.0))
        .show_ui(ui, |ui| {
            let mut choice = |ui: &mut Ui, one: &str, folder: Option<&str>, text: String| {
                if ui.selectable_label(map == one && save.as_deref() == folder, text).clicked() {
                    one.clone_into(map);
                    *save = folder.map(str::to_owned);
                }
            };
            for world in worlds {
                choice(ui, &world.map, world.save_folder.as_deref(), world_text(world));
            }
            if !worlds.is_empty() {
                ui.separator();
            }
            for known in MAPS {
                if !worlds.iter().any(|world| world.map == known) {
                    choice(ui, known, None, map_name(known));
                }
            }
        });
    spoken(list.response, "Map")
}

/// `Ragnarok`, or `Ragnarok in MyWorld` for one in another save folder.
fn place(map: &str, save: Option<&str>) -> String {
    match save {
        Some(folder) => format!("{} in {folder}", map_name(map)),
        None => map_name(map),
    }
}

/// `Ragnarok, 412 MB, played 21 Dec 18:40`, with the year once that is another one. Two worlds can be played on one
/// day, and the time then tells which came last.
fn world_text(world: &World) -> String {
    let mut text = format!("{}, {}", place(&world.map, world.save_folder.as_deref()), format_bytes(world.bytes));
    if let Some(at) = world.saved.and_then(|at| chrono::DateTime::from_timestamp(at, 0)) {
        let day = |at: chrono::DateTime<chrono::Utc>, form| at.with_timezone(&chrono::Local).format(form).to_string();
        let form = if day(at, "%Y") == day(chrono::Utc::now(), "%Y") {
            "%-d %b %H:%M"
        } else {
            "%-d %b %Y"
        };
        text += &format!(", played {}", day(at, form));
    }
    text
}

/// The installs in a folder that holds several, to choose one. Those already in the Hub can't be.
pub(super) fn install_list(ui: &mut Ui, installs: &[Install], chosen: &mut String) {
    let count = installs.len();
    if installs.iter().all(|install| install.taken) {
        ui.label(format!(
            "This folder holds {count} servers, and all of them are in the Hub already."
        ));
    } else {
        ui.label(format!("This folder holds {count} servers. Choose one."));
    }
    for install in installs {
        ui.push_id(&install.folder, |ui| {
            ui.horizontal_wrapped(|ui| {
                let radio = ui.add_enabled(
                    !install.taken,
                    egui::RadioButton::new(*chosen == install.folder, install.name.as_str()),
                );
                if spoken(radio, &format!("Choose server: {}", install.name)).clicked() {
                    chosen.clone_from(&install.folder);
                }
                let beside = if install.taken { "Already in the Hub" } else { &install.folder };
                ui.label(RichText::new(beside).color(MUTED));
            });
        });
    }
}

/// One row: its name beside what `add` draws, or above it where there is no room.
fn row(ui: &mut Ui, name: &str, add: impl FnOnce(&mut Ui)) {
    let mark = |ui: &mut Ui| {
        let label = ui.add(egui::Label::new(RichText::new(name).color(MUTED)).selectable(false));
        // What is beside it says the name too, so a screen reader hears a row once.
        ui.ctx().accesskit_node_builder(label.id, |node| node.set_hidden());
    };
    if ui.available_width() < NARROW {
        mark(ui);
        add(ui);
        ui.add_space(4.0);
        return;
    }
    ui.horizontal_top(|ui| {
        ui.allocate_ui(egui::vec2(NAMES, ui.spacing().interact_size.y), |ui| {
            ui.set_width(NAMES);
            mark(ui);
        });
        ui.vertical(add);
    });
}

/// A row that only says something, read out as one sentence.
fn fact(ui: &mut Ui, name: &str, value: &str, note: &str) {
    row(ui, name, |ui| {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let mut text = LayoutJob::default();
        text.append(value, 0.0, TextFormat::simple(font.clone(), TEXT));
        if !note.is_empty() {
            text.append(note, 12.0, TextFormat::simple(font, MUTED));
        }
        let label = ui.add(egui::Label::new(text).wrap());
        let mut said = format!("{name}, {value}");
        if !note.is_empty() {
            let mut letters = note.chars();
            let first = letters.next().into_iter().flat_map(char::to_lowercase);
            said.extend([", "]);
            said.extend(first.chain(letters));
        }
        spoken(label, &said);
    });
}

/// The ports, saying which of them are only free ones as the files name none.
fn ports(facts: &InstallFacts) -> String {
    let (game, console) = (format!("Game {}", facts.port), format!("console {}", facts.rcon_port));
    const FREE: &str = "(not found, so a free one)";
    match (facts.port_found, facts.rcon_port_found) {
        (true, _) if !facts.rcon => format!("{game}, console off"),
        (false, _) if !facts.rcon => format!("{game} {FREE}, console off"),
        (true, true) => format!("{game}, {console}"),
        (true, false) => format!("{game}, {console} {FREE}"),
        (false, true) => format!("{game} {FREE}, {console}"),
        (false, false) => format!("{game}, {console} (not found, so free ones)"),
    }
}

impl ImportReview {
    pub fn new(facts: InstallFacts, name: String, notes: Vec<String>) -> Self {
        Self {
            map: facts.map.clone().unwrap_or_default(),
            facts,
            notes,
            suggested: name.clone(),
            name,
            save: None,
            trust_backups: false,
            ask_trust: false,
        }
    }

    /// Keeps what the owner already settled in `before`, as when the same folder is read again.
    pub fn keep(&mut self, before: &Self) {
        if before.name != before.suggested {
            self.name.clone_from(&before.name);
        }
        // A world in another save folder can be gone by now.
        let there = before.save.is_none() || self.facts.world(&before.map, before.save.as_deref()).is_some();
        if self.facts.asks_map() && !before.map.is_empty() && there {
            self.map.clone_from(&before.map);
            self.save.clone_from(&before.save);
        }
    }

    /// The save folder of the world chosen, when no launch option can name it.
    fn unusable_folder(&self) -> Option<&str> {
        let folder = self.save.as_deref()?;
        crate::launch::with_save_folder("", folder).is_none().then_some(folder)
    }

    /// What the owner has to know about the map before the server starts on it.
    fn map_warnings(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.map.is_empty() {
            return lines;
        }
        let map = map_name(&self.map);
        if let Some(folder) = self.unusable_folder() {
            lines.push(format!(
                "The game can't be told to use the save folder {folder} because of its name. Rename it to letters and numbers only, then go back and read this folder again."
            ));
        }
        match self.facts.world(&self.map, self.save.as_deref()) {
            Some(World {
                wanted: Some(wanted),
                folder,
                ..
            }) => lines.push(format!(
                "The {map} world is in the folder {folder}, where the game doesn't look. Move it to {wanted} first, or a new world starts."
            )),
            None if !self.facts.worlds.is_empty() => {
                let worlds = self.facts.worlds.iter();
                let held: Vec<String> = worlds.map(|world| place(&world.map, world.save_folder.as_deref())).collect();
                lines.push(format!(
                    "There is no {map} world here yet, so it would start a new one. This folder holds {}.",
                    held.join(", ")
                ));
            }
            None if !self.facts.asks_map() => lines.push(format!("No {map} world was found, so a new one starts.")),
            _ => {}
        }
        if !MAPS.contains(&self.map.as_str()) {
            lines.push("This is a mod map. Check that its mod is on the Mods page.".into());
        }
        lines
    }

    /// Draws the review. `focus` gives the keyboard to the map when that is still to be chosen, and is then off.
    pub fn show(&mut self, ui: &mut Ui, focus: &mut bool) {
        row(ui, "Name", |ui| {
            spoken(wide_text(ui, &mut self.name), "Name");
            let hint = match &self.facts.session_name {
                Some(seen) if seen != self.name.trim() => format!("Players see \"{seen}\"."),
                _ => "Shown in this app".into(),
            };
            ui.label(RichText::new(hint).color(MUTED));
        });
        let usable = self.unusable_folder().is_none();
        let facts = &self.facts;
        if facts.asks_map() {
            row(ui, "Map", |ui| {
                match facts.worlds.as_slice() {
                    _ if facts.map.is_some() => {}
                    [] => drop(ui.label("No world was found, so a new one starts. Choose its map.")),
                    [World {
                        save_folder: Some(folder), ..
                    }] => drop(ui.label(format!(
                        "A world was found in the save folder {folder}. Choose it to keep playing it."
                    ))),
                    [_] => drop(ui.label("Choose the map this server plays.")),
                    worlds => drop(ui.label(format!(
                        "This folder holds {} worlds. Choose the one this server plays.",
                        worlds.len()
                    ))),
                }
                let picker = world_picker(ui, "import-map", &mut self.map, &mut self.save, &facts.worlds);
                if *focus && self.map.is_empty() && drawn(ui) {
                    picker.request_focus();
                    *focus = false;
                }
                if let Some(folder) = self.save.as_ref().filter(|_| usable) {
                    ui.label(format!(
                        "The server will start with the save folder {folder}. It is set for you in Launch options, under Extra arguments."
                    ));
                }
            });
        } else {
            fact(ui, "Map", &map_name(&self.map), &facts.map_note);
        }
        for warning in self.map_warnings() {
            ui.colored_label(WARN, warning);
        }
        let facts = &self.facts;
        let players = if facts.players_found {
            format!("Up to {}", facts.players)
        } else {
            format!("Up to {} (not found, so the default)", facts.players)
        };
        fact(ui, "Players", &players, "");
        fact(ui, "Join password", if facts.join_password { "Set" } else { "Not set" }, "");
        if !facts.admin_password {
            fact(ui, "Admin password", "A new one is made when you add it", "");
        }
        fact(ui, "Ports", &ports(facts), "");
        if !facts.port_found {
            ui.colored_label(
                WARN,
                "If a start script or your router uses another game port, set it in Launch options before you start the server.",
            );
        }
        let mods = match facts.mods {
            0 => "None selected".into(),
            count => format!("{count} selected"),
        };
        fact(ui, "Mods", &mods, "");
        if !facts.cluster.is_empty() {
            let folder = if facts.cluster_folder.is_empty() {
                String::new()
            } else {
                format!("({})", facts.cluster_folder)
            };
            fact(ui, "Cluster", &facts.cluster, &folder);
        }
        if !facts.event.is_empty() {
            fact(ui, "Event", &facts.event, "");
        }
        if !facts.save_folder.is_empty() && self.save.is_none() {
            fact(ui, "Save folder", &facts.save_folder, "");
        }
        if facts.auto_start {
            fact(ui, "Automatic start", "On", "");
        }
        if facts.webhook {
            fact(ui, "Alerts", "Webhook link set", "");
        }
        if !facts.backups.is_empty() {
            fact(ui, "Backups", &facts.backups, "");
            ui.label("The account running the Hub needs write access. If the drive is unavailable, backups will fail instead of switching to local saves.");
            let trust = tick(ui, &mut self.trust_backups, "I trust this backup location");
            if self.ask_trust && drawn(ui) {
                trust.scroll_to_me(Some(egui::Align::Center));
                trust.request_focus();
                self.ask_trust = false;
            }
        }
        for note in &self.notes {
            ui.colored_label(WARN, note);
        }
        ui.add_space(4.0);
        ui.label("Adding the server changes nothing in this folder. Its world, players and settings stay as they are.");
        ui.label(RichText::new("When you start it here, its name, passwords and console port are written to its settings.").color(MUTED));
    }

    /// Why the server can't be added as it stands. `taken` says whether a server already has a name.
    pub fn problem(&mut self, taken: impl FnOnce(&str) -> bool) -> Option<&'static str> {
        self.ask_trust = false;
        if self.name.trim().is_empty() {
            Some("Give your server a name")
        } else if taken(&self.name) {
            Some("Another server already has that name. Pick a different one.")
        } else if !plain_map(&self.map) {
            Some("Choose the map first")
        } else if self.unusable_folder().is_some() {
            Some("Rename that save folder first, or the server starts without its world.")
        } else if !self.facts.backups.is_empty() && !self.trust_backups {
            self.ask_trust = true;
            Some("Check the backup location and confirm that you trust it.")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(map: &str, wanted: Option<&str>) -> World {
        World {
            map: map.into(),
            bytes: 5 * 1024 * 1024,
            folder: "Old".into(),
            wanted: wanted.map(str::to_string),
            ..World::default()
        }
    }

    fn review(map: Option<&str>, worlds: Vec<World>) -> ImportReview {
        let facts = InstallFacts {
            map: map.map(str::to_string),
            worlds,
            ..InstallFacts::default()
        };
        ImportReview::new(facts, "New".into(), Vec::new())
    }

    #[test]
    fn a_map_without_its_world_is_warned_about_and_an_open_one_is_never_filled_in() {
        let two = vec![world("Ragnarok_WP", None), world("TheIsland_WP", None)];
        let mut open = review(None, two.clone());
        assert!(open.map.is_empty() && open.map_warnings().is_empty());
        assert_eq!(open.problem(|_| false), Some("Choose the map first"));
        open.map = "Valguero_WP".into();
        assert_eq!(
            open.map_warnings(),
            ["There is no Valguero world here yet, so it would start a new one. This folder holds Ragnarok, The Island."]
        );
        open.map = "Ragnarok_WP".into();
        assert!(open.map_warnings().is_empty());
        assert_eq!(open.problem(|_| false), None);
        assert_eq!(
            open.problem(|_| true),
            Some("Another server already has that name. Pick a different one.")
        );
        // The manager's map stays filled in, but can still be changed as its world is missing.
        let named = review(Some("Valguero_WP"), two);
        assert!(named.facts.asks_map() && named.map == "Valguero_WP" && named.map_warnings().len() == 1);
        let settled = review(Some("Ragnarok_WP"), vec![world("Ragnarok_WP", None)]);
        assert!(!settled.facts.asks_map() && settled.map_warnings().is_empty());
        let stray = review(None, vec![world("Ragnarok_WP", Some("Ragnarok_WP"))]);
        assert!(stray.map.is_empty(), "a world the game would not find is not taken for granted");
        let mut chosen = stray.clone();
        chosen.map = "Ragnarok_WP".into();
        assert!(
            chosen.map_warnings()[0].contains("in the folder Old") && chosen.map_warnings()[0].contains("Move it to Ragnarok_WP first")
        );
        let modded = review(Some("Svartalfheim_WP"), Vec::new());
        assert_eq!(
            modded.map_warnings(),
            [
                "No Svartalfheim world was found, so a new one starts.",
                "This is a mod map. Check that its mod is on the Mods page."
            ]
        );
    }

    #[test]
    fn a_world_in_another_save_folder_is_told_apart_and_never_left_behind_unsaid() {
        let other = |folder: &str| World {
            save_folder: Some(folder.into()),
            ..world("Ragnarok_WP", None)
        };
        let worlds = vec![world("Ragnarok_WP", None), other("MyWorld"), other("My World")];
        assert_eq!(world_text(&worlds[1]), "Ragnarok in MyWorld, 5.0 MB");
        let mut review = review(None, worlds.clone());
        review.map = "Ragnarok_WP".into();
        review.save = Some("MyWorld".into());
        assert!(review.map_warnings().is_empty());
        assert_eq!(review.problem(|_| false), None);
        // No launch option can hold this name.
        review.save = Some("My World".into());
        assert!(review.map_warnings()[0].contains("Rename it to letters and numbers only"));
        assert_eq!(
            review.problem(|_| false),
            Some("Rename that save folder first, or the server starts without its world.")
        );
        // Another map leaves both behind, and says so.
        let mut only = super::tests::review(None, vec![other("MyWorld")]);
        only.map = "TheIsland_WP".into();
        assert_eq!(
            only.map_warnings(),
            ["There is no The Island world here yet, so it would start a new one. This folder holds Ragnarok in MyWorld."]
        );
        // The folder can be gone once it is read again.
        let mut again = super::tests::review(None, vec![world("Ragnarok_WP", None)]);
        again.keep(&review);
        assert!(again.map.is_empty() && again.save.is_none(), "it is asked again");
    }

    #[test]
    fn ports_that_are_only_free_ones_say_so() {
        let mut facts = InstallFacts {
            port: 7778,
            rcon_port: 27020,
            rcon: true,
            port_found: true,
            rcon_port_found: true,
            ..InstallFacts::default()
        };
        assert_eq!(ports(&facts), "Game 7778, console 27020");
        facts.port_found = false;
        assert_eq!(ports(&facts), "Game 7778 (not found, so a free one), console 27020");
        facts.rcon_port_found = false;
        assert_eq!(ports(&facts), "Game 7778, console 27020 (not found, so free ones)");
        facts.rcon = false;
        assert_eq!(ports(&facts), "Game 7778 (not found, so a free one), console off");
    }

    #[test]
    fn reading_the_same_folder_again_keeps_what_was_settled() {
        let two = vec![world("Ragnarok_WP", None), world("TheIsland_WP", None)];
        let mut before = review(None, two.clone());
        before.name = "Mine".into();
        before.map = "TheIsland_WP".into();
        before.trust_backups = true;
        let mut again = review(None, two);
        again.keep(&before);
        assert_eq!((again.name.as_str(), again.map.as_str()), ("Mine", "TheIsland_WP"));
        assert!(!again.trust_backups, "a backup folder is looked at afresh");
        // The files say it now, so an earlier choice no longer counts.
        let mut settled = review(Some("Ragnarok_WP"), vec![world("Ragnarok_WP", None)]);
        settled.keep(&before);
        assert_eq!(settled.map, "Ragnarok_WP");
    }

    #[test]
    fn worlds_show_their_size_and_the_day_they_were_played() {
        let at = chrono::Local::now().timestamp();
        let mut world = world("Ragnarok_WP", None);
        assert_eq!(world_text(&world), "Ragnarok, 5.0 MB");
        world.saved = Some(at);
        let today = chrono::DateTime::from_timestamp(at, 0).unwrap().with_timezone(&chrono::Local);
        let today = today.format("%-d %b %H:%M").to_string();
        assert_eq!(world_text(&world), format!("Ragnarok, 5.0 MB, played {today}"));
        world.saved = Some(0);
        assert!(world_text(&world).contains("19"), "another year is written out");
    }
}
