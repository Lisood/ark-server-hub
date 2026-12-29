//! Adding a server that is already on the host: the same review as for one on this PC, of what the host found.
use super::super::super::import_review::{drawn, install_list, press_once, ImportReview};
use super::*;
use crate::import::{Install, InstallFacts};

/// The host says what an install holds, takes the map with a preview, and lists the installs of a folder with several.
pub(super) const FOUND: &str = "profileImportFound";

#[derive(Default)]
struct Plan {
    id: String,
    name: String,
    map: String,
    save: Option<String>,
}

pub(super) struct HostInstall {
    /// As picked. It may hold several installs, of which `chosen` is the folder of one.
    folder: String,
    installs: Vec<Install>,
    chosen: String,
    /// The preview on its way, and when it was asked for.
    waiting: Option<(String, Instant)>,
    review: Option<ImportReview>,
    /// What the host would add as it was last asked.
    plan: Plan,
    /// The owner wants it added, once the host has taken the name and map they settled.
    adding: bool,
    error: String,
    focus: bool,
}

impl HostInstall {
    /// The part of an answer that has to stay the same for a review to still hold. A running server's world grows.
    fn settled(review: &ImportReview) -> (InstallFacts, &[String]) {
        let facts = InstallFacts {
            worlds: Vec::new(),
            ..review.facts.clone()
        };
        (facts, &review.notes)
    }

    /// Takes in the host's answer. True when it is what the owner has reviewed and asked to add.
    fn answered(&mut self, answer: Result<Value, String>) -> bool {
        self.waiting = None;
        self.focus = true;
        let adding = std::mem::take(&mut self.adding);
        let plan = match answer {
            Ok(mut body) => body["plan"].take(),
            Err(why) => {
                self.error = why;
                return false;
            }
        };
        let targets = &plan["targets"];
        let found = &targets["found"];
        let installs: Vec<Install> = serde_json::from_value(found["installs"].clone()).unwrap_or_default();
        if !installs.is_empty() {
            self.chosen = installs
                .iter()
                .find(|install| !install.taken)
                .map(|install| install.folder.clone())
                .unwrap_or_default();
            self.installs = installs;
            self.review = None;
            return false;
        }
        let first = &targets["profiles"][0];
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let Ok(facts) = serde_json::from_value::<InstallFacts>(found["facts"].clone()) else {
            self.error = "The host's answer couldn't be read, so nothing was added. Update the Hub on both computers and try again.".into();
            return false;
        };
        let notes = serde_json::from_value(found["notes"].clone()).unwrap_or_default();
        self.plan = Plan {
            id: text(&plan["id"]),
            name: text(&first["name"]),
            map: text(&first["map"]),
            save: targets["request"]["saveFolder"].as_str().map(str::to_owned),
        };
        let mut review = ImportReview::new(facts, self.plan.name.clone(), notes);
        let mut same = false;
        if let Some(before) = &self.review {
            same = Self::settled(before) == Self::settled(&review);
            review.keep(before);
            review.trust_backups = before.trust_backups && before.facts.backups == review.facts.backups;
        }
        self.review = Some(review);
        if adding && !same {
            self.error = "What the host found has changed. Look it over and add it again.".into();
        }
        adding && same
    }
}

impl App {
    /// Asks the host what is in `folder`, for its owner to review.
    pub(super) fn client_review_install(&mut self, folder: String) {
        let install = HostInstall {
            folder,
            installs: Vec::new(),
            chosen: String::new(),
            waiting: None,
            review: None,
            plan: Plan::default(),
            adding: false,
            error: String::new(),
            focus: true,
        };
        if let Some(admin) = self.admin() {
            admin.install = Some(install);
        }
        self.client_ask_install();
    }

    /// Previews the install as it is settled so far.
    fn client_ask_install(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let refusal = link.refusal("profileImport");
        let Some(install) = link.admin.install.as_mut() else { return };
        install.error.clear();
        if let Some(why) = refusal {
            install.adding = false;
            install.error = why;
            return;
        }
        let folder = if install.chosen.is_empty() {
            &install.folder
        } else {
            &install.chosen
        };
        let mut body = json!({"kind": "install", "folder": folder});
        if let Some(review) = &install.review {
            body["name"] = json!(review.name.trim());
            if !review.map.is_empty() {
                body["map"] = json!(review.map);
            }
            if let Some(folder) = &review.save {
                body["saveFolder"] = json!(folder);
            }
        }
        link.admin.asked += 1;
        let key = format!("admin-plan:profileImport:{}", link.admin.asked);
        install.waiting = Some((key.clone(), Instant::now()));
        lock(&link.session.view).reads.remove(&key);
        link.session.send(Command::Preview {
            key,
            operation: "profileImport",
            path: "/api/host/1/profiles/import/preview".into(),
            body,
        });
    }

    pub(super) fn client_install_frame(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(mut install) = link.admin.install.take() else { return };
        press_once(ctx);
        let host = link.host_name();
        let mut add = false;
        if let Some((key, asked)) = install.waiting.clone() {
            let answer = lock(&link.session.view).reads.remove(&key);
            match answer {
                Some(answer) => add = install.answered(answer.result),
                None if asked.elapsed() >= PLAN_WAIT => {
                    add = install.answered(Err(format!("{host} didn't answer, so nothing was done. Try again.")));
                }
                None => ctx.request_repaint_after(no_faster(Duration::from_millis(100))),
            }
        }
        let servers: Vec<(String, String)> = self
            .engine
            .config()
            .servers
            .iter()
            .map(|s| (s.name.clone(), s.endpoint.clone()))
            .collect();
        // The host names the server that has the folder, which is one of those on its screens.
        let user = servers
            .iter()
            .find(|(name, _)| install.error == format!("{name} already uses that folder."));
        let (mut close, mut back, mut ask, mut open) = (false, false, false, None);
        let choosing = install.review.is_none() && !install.installs.is_empty();
        let title = if install.review.is_some() {
            "Review your server"
        } else {
            "Server folder"
        };
        let shown = modal(ctx, "host-install", |ui| {
            ui.set_width((ctx.content_rect().width() - 100.0).clamp(180.0, 560.0));
            close |= closable_title(ui, title);
            if install.waiting.is_some() {
                busy_line(ui, format!("Reading server settings on {host}…"));
                close |= ui.button("Cancel").clicked();
                return;
            }
            ui.add(egui::Label::new(RichText::new(install.folder.as_str()).color(MUTED)).wrap());
            let error_room = if install.error.is_empty() { 0.0 } else { 80.0 };
            if install.review.is_some() || choosing {
                let room = (ctx.content_rect().height() - 240.0 - error_room).max(96.0);
                egui::ScrollArea::vertical()
                    .id_salt(("host-install", choosing))
                    .max_height(room)
                    .min_scrolled_height(room)
                    .show(ui, |ui| match &mut install.review {
                        Some(review) => review.show(ui, &mut install.focus),
                        None => install_list(ui, &install.installs, &mut install.chosen),
                    });
            }
            if !install.error.is_empty() {
                egui::ScrollArea::vertical()
                    .id_salt("host-install-error")
                    .max_height(error_room)
                    .min_scrolled_height(error_room)
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(install.error.as_str()).color(BAD)).wrap());
                        if let Some((name, endpoint)) = user {
                            let name = super::super::super::dialogs::button_name(name);
                            if ui.button(format!("Open {name}")).clicked() {
                                open = Some(endpoint.clone());
                            }
                        }
                    });
            }
            ui.add_space(8.0);
            super::super::super::dialogs::actions(ui, |ui| {
                let (label, off) = match &install.review {
                    Some(review) => (
                        format!("Add server on {host}"),
                        review.map.is_empty().then_some("Choose the map first"),
                    ),
                    None if choosing => (
                        "Continue".into(),
                        install
                            .chosen
                            .is_empty()
                            .then_some("Every server in this folder is in the Hub already"),
                    ),
                    None => ("Try again".into(), None),
                };
                let go = ui.add_enabled(off.is_none(), styled(&label, Look::Primary));
                if install.focus && drawn(ui) {
                    go.request_focus();
                    install.focus = false;
                }
                ask |= explained(go, off).clicked();
                back |= ui.button("Back").clicked();
                close |= ui.button("Not now").clicked();
            });
        });
        // A click beside the window doesn't throw away what was settled, as in the setup for this PC.
        let escape = shown.is_top_modal && !shown.any_popup_open;
        if escape && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            // Escape gives up the wait, and otherwise goes back a step as Back does.
            if install.waiting.is_some() {
                close = true;
            } else {
                back = true;
            }
        }
        if let Some(endpoint) = open {
            let index = self.engine.config().servers.iter().position(|server| server.endpoint == endpoint);
            if let Some(index) = index {
                self.open_server_at(index, Some((Page::Overview, 0)));
            }
            return;
        }
        if close {
            return;
        }
        if back {
            if install.review.take().is_some() && !install.installs.is_empty() {
                install.error.clear();
                install.focus = true;
                self.client.as_mut().expect("drawn above").admin.install = Some(install);
            } else {
                self.client_open_import(0);
                if let Some(dialog) = self.admin().and_then(|admin| admin.import.as_mut()) {
                    dialog.folder = install.folder;
                }
            }
            return;
        }
        if ask {
            install.error.clear();
            if let Some(review) = &mut install.review {
                let plan = &install.plan;
                let taken = |name: &str| servers.iter().any(|(other, _)| other.trim().eq_ignore_ascii_case(name.trim()));
                if let Some(problem) = review.problem(taken) {
                    install.error = problem.into();
                    ask = false;
                } else if plan.name == review.name.trim() && plan.map == review.map && plan.save == review.save {
                    add = true;
                    ask = false;
                } else {
                    install.adding = true;
                }
            }
        }
        let link = self.client.as_mut().expect("drawn above");
        if add {
            link.session.send(Command::Call(Call {
                profile: None,
                label: format!("Add {} on {host}", install.plan.name),
                operation: "profileImport",
                path: "/api/host/1/profiles/import/execute".into(),
                body: json!({"planId": install.plan.id}),
            }));
            return;
        }
        link.admin.install = Some(install);
        if ask {
            self.client_ask_install();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::super::tests::{answer, host, view};
    use super::*;
    use crate::ui::tests::{click_named, draw_headless, Drawn};
    use std::sync::mpsc::Receiver;

    const SIZE: egui::Vec2 = egui::vec2(860.0, 620.0);

    /// A host's screens with the add dialog open on a folder, on a host that says what it finds when `found`.
    fn asked(address: &str, found: bool) -> (egui::Context, App, Receiver<Command>) {
        let (mut app, commands) = host(address);
        if found {
            view(&app).operations[FOUND] = json!(1);
        }
        app.client_open_import(0);
        app.admin().unwrap().import.as_mut().unwrap().folder = "/srv/ark/bay".into();
        (egui::Context::default(), app, commands)
    }

    fn draw(ctx: &egui::Context, app: &mut App) -> Drawn {
        (0..3)
            .map(|_| draw_headless(ctx, SIZE, Vec::new(), &mut |ui| app.client_admin_frame(ui.ctx())))
            .last()
            .unwrap()
    }

    fn click(ctx: &egui::Context, app: &mut App, name: &str) -> Drawn {
        draw(ctx, app);
        click_named(ctx, SIZE, name, &mut |ui| app.client_admin_frame(ui.ctx()));
        draw(ctx, app)
    }

    fn asks_name(shown: &Drawn) -> bool {
        let boxes = shown.nodes.iter().filter(|node| node.0 == egui::accesskit::Role::TextInput);
        boxes.count() == 2 // Beside the folder's.
    }

    fn preview(commands: &Receiver<Command>) -> (String, Value) {
        commands
            .try_iter()
            .find_map(|command| match command {
                Command::Preview { key, body, .. } => Some((key, body)),
                _ => None,
            })
            .expect("the host is asked")
    }

    fn call(commands: &Receiver<Command>) -> Option<Call> {
        commands.try_iter().find_map(|command| match command {
            Command::Call(call) => Some(call),
            _ => None,
        })
    }

    fn plan(id: &str, name: &str, map: &str, facts: Value) -> Result<Value, String> {
        Ok(json!({"plan": {"id": id, "targets": {
            "kind": "install",
            "profiles": [{"name": name, "folder": "/srv/ark/bay", "map": map}],
            "found": {"facts": facts, "notes": [], "installs": []},
        }}}))
    }

    #[test]
    fn a_hosts_install_is_reviewed_with_its_map_before_it_is_added() {
        let (ctx, mut app, commands) = asked("review.test", true);
        let shown = draw(&ctx, &mut app);
        assert!(!asks_name(&shown), "the review asks for the name");
        let shown = click(&ctx, &mut app, "Preview on Box");
        assert!(shown.text.contains("Reading server settings on Box"), "{}", shown.text);
        let (key, body) = preview(&commands);
        assert_eq!(body, json!({"kind": "install", "folder": "/srv/ark/bay"}));

        let worlds = json!([
            {"map": "Ragnarok_WP", "bytes": 9, "folder": "Ragnarok_WP"},
            {"map": "TheIsland_WP", "bytes": 9, "folder": "TheIsland_WP"},
        ]);
        let facts = json!({"sessionName": "Bay", "players": 40, "playersFound": true, "joinPassword": true, "worlds": worlds});
        answer(&app, &key, plan("p1", "Bay", "TheIsland_WP", facts.clone()));
        let shown = draw(&ctx, &mut app);
        assert!(shown.text.contains("Review your server"), "{}", shown.text);
        assert!(shown.named("Add server on Box").unwrap().2, "no map is chosen yet");

        // The map is one the plan doesn't have, so the host plans again and is then told to go on.
        app.admin().unwrap().install.as_mut().unwrap().review.as_mut().unwrap().map = "Ragnarok_WP".into();
        click(&ctx, &mut app, "Add server on Box");
        let (key, body) = preview(&commands);
        assert_eq!(
            body,
            json!({"kind": "install", "folder": "/srv/ark/bay", "name": "Bay", "map": "Ragnarok_WP"})
        );
        // Its world grew meanwhile, as one that is played on does.
        let mut grown = facts.clone();
        grown["worlds"][0]["bytes"] = json!(12);
        answer(&app, &key, plan("p2", "Bay", "Ragnarok_WP", grown));
        draw(&ctx, &mut app);
        let sent = call(&commands).expect("it is added");
        assert_eq!(
            (sent.path.as_str(), &sent.body),
            ("/api/host/1/profiles/import/execute", &json!({"planId": "p2"}))
        );
        assert!(app.admin().unwrap().install.is_none());
    }

    #[test]
    fn what_changed_on_the_host_is_looked_over_again() {
        let (ctx, mut app, commands) = asked("changed.test", true);
        click(&ctx, &mut app, "Preview on Box");
        let facts = |port: u16| json!({"map": "Ragnarok_WP", "players": 40, "port": port});
        answer(&app, &preview(&commands).0, plan("p1", "Bay", "Ragnarok_WP", facts(7777)));
        draw(&ctx, &mut app);
        app.admin().unwrap().install.as_mut().unwrap().review.as_mut().unwrap().name = "My bay".into();
        click(&ctx, &mut app, "Add server on Box");
        answer(&app, &preview(&commands).0, plan("p2", "My bay", "Ragnarok_WP", facts(7800)));
        let shown = draw(&ctx, &mut app);
        assert!(shown.text.contains("What the host found has changed."), "{}", shown.text);
        assert!(call(&commands).is_none(), "nothing is added unseen");
        // Now it is what was reviewed.
        click(&ctx, &mut app, "Add server on Box");
        assert_eq!(call(&commands).expect("it is added").body, json!({"planId": "p2"}));
    }

    #[test]
    fn a_world_in_another_save_folder_of_the_host_is_asked_for_by_its_folder() {
        let (ctx, mut app, commands) = asked("saves.test", true);
        click(&ctx, &mut app, "Preview on Box");
        let worlds = json!([{"map": "Ragnarok_WP", "bytes": 9, "folder": "Ragnarok_WP", "saveFolder": "MyWorld"}]);
        let facts = json!({"players": 40, "playersFound": true, "worlds": worlds});
        answer(&app, &preview(&commands).0, plan("p1", "Bay", "Ragnarok_WP", facts.clone()));
        let shown = draw(&ctx, &mut app);
        assert!(
            shown.text.contains("A world was found in the save folder MyWorld."),
            "{}",
            shown.text
        );
        // The plan has the same name and map, but not that folder, so it is not the one to go on with.
        let review = app.admin().unwrap().install.as_mut().unwrap().review.as_mut().unwrap();
        (review.map, review.save) = ("Ragnarok_WP".into(), Some("MyWorld".into()));
        click(&ctx, &mut app, "Add server on Box");
        let (key, body) = preview(&commands);
        assert_eq!((&body["map"], &body["saveFolder"]), (&json!("Ragnarok_WP"), &json!("MyWorld")));
        let mut planned = plan("p2", "Bay", "Ragnarok_WP", facts).unwrap();
        planned["plan"]["targets"]["request"] = json!({"saveFolder": "MyWorld"});
        answer(&app, &key, Ok(planned));
        draw(&ctx, &mut app);
        assert_eq!(call(&commands).expect("it is added").body, json!({"planId": "p2"}));
    }

    #[test]
    fn a_folder_in_use_on_the_host_opens_the_server_that_has_it() {
        let (ctx, mut app, commands) = asked("names.test", true);
        // The one name is part of the other.
        {
            let mut config = app.engine.config();
            config.servers[0].name = "Island".into();
            let mut big = config.servers[0].clone();
            (big.name, big.endpoint) = ("Big Island".into(), "two".into());
            config.servers.push(big);
        }
        click(&ctx, &mut app, "Preview on Box");
        answer(&app, &preview(&commands).0, Err("Big Island already uses that folder.".into()));
        let shown = draw(&ctx, &mut app);
        assert!(shown.named("Open Island").is_none(), "{:?}", shown.nodes);
        click(&ctx, &mut app, "Open Big Island");
        assert!(app.view == crate::ui::View::Server(1));
    }

    #[test]
    fn a_refusal_and_several_installs_on_the_host_leave_a_way_on() {
        let (ctx, mut app, commands) = asked("several.test", true);
        click(&ctx, &mut app, "Preview on Box");
        answer(&app, &preview(&commands).0, Err("The Island already uses that folder.".into()));
        let shown = draw(&ctx, &mut app);
        assert!(
            shown.named("Try again").is_some() && shown.named("Back").is_some(),
            "{:?}",
            shown.nodes
        );
        // Back keeps the folder that was typed.
        click(&ctx, &mut app, "Back");
        assert_eq!(app.admin().unwrap().import.as_ref().unwrap().folder, "/srv/ark/bay");

        click(&ctx, &mut app, "Preview on Box");
        let several = json!({"plan": {"id": "p", "targets": {"profiles": [{}], "found": {"facts": {}, "notes": [], "installs": [
            {"name": "a", "folder": "/srv/ark/bay/a", "taken": true},
            {"name": "b", "folder": "/srv/ark/bay/b", "taken": false},
        ]}}}});
        answer(&app, &preview(&commands).0, Ok(several));
        let shown = draw(&ctx, &mut app);
        assert!(shown.text.contains("This folder holds 2 servers. Choose one."), "{}", shown.text);
        let shown = click(&ctx, &mut app, "Continue");
        assert_eq!(preview(&commands).1["folder"], "/srv/ark/bay/b");
        // Giving up the wait closes it, and nothing was asked of the host but to look.
        assert!(shown.named("Cancel").is_some());
        draw(&ctx, &mut app);
        click(&ctx, &mut app, "Cancel");
        assert!(app.admin().unwrap().install.is_none() && call(&commands).is_none());
    }

    #[test]
    fn an_older_host_keeps_its_name_box_and_its_own_preview() {
        let (ctx, mut app, commands) = asked("older.test", false);
        assert!(asks_name(&draw(&ctx, &mut app)));
        click(&ctx, &mut app, "Preview on Box");
        assert_eq!(preview(&commands).1, json!({"kind": "install", "folder": "/srv/ark/bay"}));
        assert!(app.admin().unwrap().install.is_none(), "the plan's own window shows it");
    }
}
