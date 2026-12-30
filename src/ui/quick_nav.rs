//! Find a page by task or switch servers without changing the order of the rail.
use super::theme::*;
use super::{app_settings, App, Page, View, NAV};
use eframe::egui::{self, Key, Modifiers, RichText};

#[derive(Default)]
pub(super) struct Picker {
    query: String,
    selected: Option<egui::Id>,
    focused: bool,
    choosing_for: Option<Destination>,
    /// None when Help opened the server chooser directly.
    previous_query: Option<String>,
}

#[derive(Clone, Copy)]
struct Destination {
    page: Page,
    mark: &'static str,
    label: &'static str,
    tab: Option<usize>,
}

/// Where the mod update options stand among the tasks of Mods.
pub(super) const MOD_UPDATES: usize = 2;

// A bare page keeps its last tab when already open. A task names an explicit tab.
pub(super) fn tasks(page: Page, remote: bool) -> &'static [(&'static str, &'static str)] {
    match page {
        Page::Console => &[("Live output", "commands rcon"), ("Chat", "broadcast"), ("Log files", "logs")][..if remote { 2 } else { 3 }],
        Page::Players => &[
            ("Online", "kick"),
            ("History", "player search"),
            ("Banned", "ban list unban"),
            ("Whitelist", "allow list allowlist"),
            ("Admins", "administrators"),
            (
                "Find a player",
                "all servers global search lost missing survivor character restore investigate find survivor eos",
            ),
        ],
        Page::Backups if remote => &[
            ("World backups", "restore zip"),
            ("Player profiles", "restore player"),
            ("Settings files", "restore ini"),
            ("Options", "backup frequency retention"),
            ("Test a download", "verify downloaded backup offline recovery archive zip ashb"),
        ],
        Page::Backups => &[
            ("World backups", "restore zip"),
            ("Player profiles", "restore player"),
            ("Settings files", "restore ini"),
            ("Options", "backup frequency retention"),
            ("Remote copies", "s3 cloud bucket upload network folder bandwidth"),
        ],
        Page::GameSettings => &[
            (
                "Settings",
                "rates taming breeding dlc dragontopia elemental shutdown golden isles trench outposts sky platform lost colony bunkers cryo hospital bloodforge extinction titan gacha genesis hexagons club ark bobs tall tales cosmo armadoggo tides of fortune ships valguero memorial astraeos teleport",
            ),
            ("Raw files", "game.ini gameusersettings.ini"),
            ("Game data", "editors"),
            ("Copy and import", "transfer"),
            ("Advanced", "custom sections"),
        ][..if remote { 3 } else { 5 }],
        Page::Schedule => &[
            ("Restarts", "reboot schedule timed memory"),
            ("Wipes", "world wipe wild dinos timer respawn"),
            ("Events", "seasonal"),
        ],
        Page::Messages => &[
            ("Warnings", "player warnings warn countdowns steps notices"),
            ("Scheduled messages", "announcements broadcast repeat timed chat"),
        ],
        Page::Mods => &[
            ("Installed mods", "load order"),
            ("Browse CurseForge", "find mods"),
            // Not a tab of its own: a section of the first one.
            ("Mod updates", "restart when a mod updates download mods fresh startup"),
        ],
        Page::ServerApi if !remote && crate::engine::Engine::API_BYPASS_SUPPORTED => &[
            (
                "Plugins",
                "addon addons installed manage adopt enable disable turn on off configure settings config json add install update updates zip download release remove undo rollback",
            ),
            (
                "ArkAPI",
                "asaapi loader core options install update remove recovery bypass direct start once without stuck download check cdn version.dll",
            ),
            ("Plugin history", "addon activity changes"),
        ],
        _ => &[],
    }
}

impl Picker {
    pub(super) fn with_query(query: &str) -> Self {
        Self {
            query: query.into(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy)]
enum Target {
    Home,
    HubCopies,
    Settings(usize),
    /// A section of the General tab of App settings.
    General(&'static str),
    Page(Destination),
    Server(usize),
}

impl App {
    /// Help is outside a server's pages. Ask which server to use unless only one exists.
    pub(super) fn open_guide_task(&mut self, page: Page, tab: usize, label: &'static str) {
        let Some(&(_, _, mark)) = NAV.iter().flat_map(|(_, pages)| pages.iter()).find(|(p, _, _)| *p == page) else {
            return;
        };
        let dest = Destination {
            page,
            mark,
            label,
            tab: Some(tab),
        };
        let count = self.engine.config().servers.len();
        match count {
            0 => self.engine.toast("Add a server first to open its settings."),
            1 => self.open_destination(0, dest),
            _ => {
                self.quick_nav = Some(Picker {
                    choosing_for: Some(dest),
                    ..Default::default()
                });
            }
        }
    }

    fn open_destination(&mut self, index: usize, dest: Destination) {
        let same_page = self.view == View::Server(index) && self.page == dest.page;
        let mut tab = dest.tab.unwrap_or(if same_page { self.tab } else { 0 });
        if (dest.page, tab) == (Page::Mods, MOD_UPDATES) {
            tab = 0;
            self.mods.show_updates();
        }
        self.open_server_at(index, Some((dest.page, tab)));
    }

    pub(super) fn show_quick_nav(&mut self, ctx: &egui::Context) {
        let Some(mut picker) = self.quick_nav.take() else { return };
        if self.dialog.is_some() || self.wizard.is_some() {
            return;
        }
        let mut chosen = None;
        let mut back = false;
        // A host can change its list between a press and release. Track rows by server,
        // never by position. Release the lock before laying out the results.
        let servers: Vec<_> = self
            .engine
            .config()
            .servers
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), egui::Id::unique(("go-to-server", s.local_name(i)))))
            .collect();
        let active = match self.view {
            View::Server(i) if i < servers.len() => Some(i),
            _ if servers.len() == 1 => Some(0),
            _ => None,
        };
        let shown = modal(ctx, "go-to", |ui| {
            ui.set_width((ctx.content_rect().width() - 80.0).clamp(300.0, 490.0));
            let title = picker
                .choosing_for
                .map_or_else(|| "Go to".to_string(), |dest| format!("Choose a server for {}", dest.label));
            if closable_title(ui, title) {
                return true;
            }
            let first = !picker.focused;
            let search = ui.make_persistent_id(("destination", picker.choosing_for.is_some()));
            let mut move_by = 0;
            let mut enter = false;
            if ui.memory(|m| m.has_focus(search)) {
                ui.input_mut(|i| {
                    move_by =
                        i32::from(i.consume_key(Modifiers::NONE, Key::ArrowDown)) - i32::from(i.consume_key(Modifiers::NONE, Key::ArrowUp));
                    enter = i.consume_key(Modifiers::NONE, Key::Enter);
                });
            }
            let hint = if picker.choosing_for.is_some() {
                "Find a server"
            } else {
                "Search servers, pages or tasks, such as ports or backups"
            };
            let field = ui.add(
                search_field(&mut picker.query)
                    .id(search)
                    .hint_text(hint)
                    .desired_width(f32::INFINITY),
            );
            let field = spoken(
                field,
                if picker.choosing_for.is_some() {
                    "Find a server"
                } else {
                    "Find a page, task or server"
                },
            );
            if first {
                // A click on the title bar can still move focus during the opening frame.
                picker.focused = field.has_focus();
                field.request_focus();
            }
            let reset = field.changed() || first;
            let query = picker.query.trim().to_lowercase();
            let mut rows = Vec::new();
            let mut add = |target, label: &str, group: &str, hints: &str| {
                let title = label.to_lowercase();
                let rank = if query.is_empty() || title == query {
                    0
                } else if title.contains(&query)
                    || matches!(target, Target::Page(_))
                        && query.split_once(' ').is_some_and(|(section, name)| {
                            name == title && hints.split_whitespace().next().is_some_and(|s| s.eq_ignore_ascii_case(section))
                        })
                {
                    1
                } else {
                    let words = format!("{title} {hints}").to_lowercase();
                    if !query.split_whitespace().all(|word| words.contains(word)) {
                        return;
                    }
                    if matches!(target, Target::General(_) | Target::Page(Destination { tab: Some(_), .. })) {
                        2
                    } else {
                        3
                    }
                };
                let id = match target {
                    Target::Server(i) => servers[i].1,
                    Target::Page(dest) => ui.make_persistent_id(("page", dest.page as u8, dest.tab, active.map(|i| servers[i].1))),
                    Target::Settings(i) => ui.make_persistent_id(("app", i)),
                    Target::General(name) => ui.make_persistent_id(("app-section", name)),
                    Target::Home => ui.make_persistent_id("home"),
                    Target::HubCopies => ui.make_persistent_id("hub-copies"),
                };
                rows.push((rank, target, label.to_owned(), group.to_owned(), id));
            };
            if picker.choosing_for.is_none() {
                add(Target::Home, "Server dashboard", "Home", "all servers");
                if !servers.is_empty() {
                    let group = active.map_or("Choose server", |i| servers[i].0.as_str());
                    for (section, &(page, label, mark)) in NAV
                        .iter()
                        .flat_map(|(section, pages)| pages.iter().map(move |page| (*section, page)))
                    {
                        let extra = match page {
                            Page::Backups => "zip undo",
                            Page::Launch => "rcon hexagon store DisableHexagonStore kick idle players EnableIdlePlayerKick destroy abandoned structures AutoDestroyStructures",
                            Page::Overview => "join address folder",
                            Page::Updates => {
                                "install game automatically look for interval steam patch crash recovery keep running auto start startup timeout stuck"
                            }
                            _ => "",
                        };
                        add(
                            Target::Page(Destination {
                                page,
                                mark,
                                label,
                                tab: None,
                            }),
                            label,
                            group,
                            &format!("{section} {} {} {extra}", page.also_known_as().unwrap_or_default(), page.help()),
                        );
                        if !query.is_empty()
                            && (matches!(page, Page::Schedule | Page::Messages | Page::ServerApi) || !label.to_lowercase().contains(&query))
                        {
                            for (tab, &(name, hints)) in tasks(page, self.on_client()).iter().enumerate() {
                                add(
                                    Target::Page(Destination {
                                        page,
                                        mark,
                                        label: name,
                                        tab: Some(tab),
                                    }),
                                    name,
                                    label,
                                    &format!("{section} {label} {hints}"),
                                );
                            }
                        }
                    }
                }
                for (i, tab) in app_settings::TABS.iter().enumerate() {
                    let extra = match *tab {
                        "General" => "startup steamcmd theme font updates",
                        "Remote console" => "rcon",
                        "Alert links" => "webhooks",
                        "Help" => "guides troubleshooting support tutorials",
                        _ => "",
                    };
                    add(Target::Settings(i), tab, "App settings", &format!("app settings {extra}"));
                }
                if !query.is_empty() {
                    let local = !self.on_client();
                    for section in app_settings::SECTIONS
                        .iter()
                        .filter(|s| super::help::Target::General(s.name).available(local))
                    {
                        add(Target::General(section.name), section.name, "App settings", section.keywords);
                    }
                }
                if !self.on_client() && !query.is_empty() {
                    add(
                        Target::HubCopies,
                        "Remote copies for Server Hub",
                        "App settings",
                        "tools upload backups s3 cloud network folder decrypt recovery",
                    );
                }
            }
            for (i, (name, _)) in servers.iter().enumerate() {
                add(Target::Server(i), name, "Server", "");
            }
            rows.sort_by_key(|row| row.0);
            let previous = picker.selected.and_then(|id| rows.iter().position(|row| row.4 == id));
            let lost_selection = !reset && picker.selected.is_some() && previous.is_none();
            // Enter from the previous frame must never open a replacement server.
            enter &= !lost_selection;
            let selected_index = (if reset { 0 } else { previous.unwrap_or_default() })
                .saturating_add_signed(move_by as isize)
                .min(rows.len().saturating_sub(1));
            picker.selected = rows.get(selected_index).map(|row| row.4);
            let height = (ctx.content_rect().height() - 244.0).clamp(100.0, 322.0);
            egui::ScrollArea::vertical()
                .max_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    if rows.is_empty() {
                        ui.label(RichText::new("No matches. Try a shorter name or another keyword.").color(MUTED));
                    }
                    for (_, target, label, group, id) in &rows {
                        let selected = Some(*id) == picker.selected;
                        let width = ui.available_width();
                        let (_, rect) = ui.allocate_space(egui::vec2(width, 36.0));
                        let response = ui.interact(rect, *id, egui::Sense::click());
                        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{label}, {group}")));
                        if response.hovered() || selected {
                            ui.painter().rect_filled(rect, 5.0, if selected { CARD } else { HOVER });
                        }
                        let centre = rect.left_center() + egui::vec2(20.0, 0.0);
                        if let Target::Server(_) = target {
                            paint_badge(
                                ui.painter(),
                                egui::Rect::from_center_size(centre, egui::Vec2::splat(26.0)),
                                label,
                                selected,
                            );
                        } else {
                            let mark = match target {
                                Target::Page(dest) => dest.mark,
                                Target::Home => icon::HOME,
                                Target::HubCopies => icon::TOOLS,
                                Target::Settings(i) => app_settings::TAB_ICONS[*i],
                                _ => icon::SETTINGS,
                            };
                            ui.painter().text(
                                centre,
                                egui::Align2::CENTER_CENTER,
                                mark,
                                egui::FontId::proportional(scale::LEAD),
                                if selected { ACCENT } else { MUTED },
                            );
                        }
                        let room = (width - 32.0).max(0.0);
                        let left = one_line(ui, label, scale::BODY, if selected { ACCENT } else { TEXT }, room * 0.60 - 16.0);
                        let right = one_line(ui, group, scale::SMALL, MUTED, room * 0.40 - 14.0);
                        let response = if left.elided || right.elided {
                            response.on_hover_text(format!("{label}\n{group}"))
                        } else {
                            response
                        };
                        ui.painter()
                            .galley(rect.left_center() + egui::vec2(42.0, -left.size().y / 2.0), left, TEXT);
                        ui.painter().galley(
                            rect.right_center() - egui::vec2(right.size().x + 10.0, right.size().y / 2.0),
                            right,
                            MUTED,
                        );
                        if selected && (reset || lost_selection || move_by != 0) || response.gained_focus() {
                            response.scroll_to_me(reset.then_some(egui::Align::TOP));
                        }
                        if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() || (enter && selected) {
                            chosen = Some(*target);
                        }
                    }
                });
            ui.horizontal_wrapped(|ui| {
                if picker.choosing_for.is_some() {
                    back = ui.button("Back").clicked();
                }
                ui.label(
                    RichText::new("Use the arrow keys to choose, Enter to open or Esc to close.")
                        .small()
                        .color(MUTED),
                );
            });
            false
        });
        if shown.inner || shown.should_close() {
            return;
        }
        if back {
            self.quick_nav = picker.previous_query.as_deref().map(Picker::with_query);
            return;
        }
        match chosen {
            Some(Target::Home) => self.view = View::Home,
            Some(Target::HubCopies) => {
                self.view = View::AppSettings;
                self.tab = 5;
                self.offsite.open_tools();
            }
            Some(Target::Settings(i)) => {
                self.view = View::AppSettings;
                self.tab = i;
                self.offsite.tools_open = false;
            }
            Some(Target::General(name)) => self.open_general_section(ctx, name),
            Some(Target::Page(dest)) => match active {
                Some(i) => self.open_destination(i, dest),
                None => {
                    self.quick_nav = Some(Picker {
                        choosing_for: Some(dest),
                        previous_query: Some(picker.query),
                        ..Default::default()
                    })
                }
            },
            Some(Target::Server(i)) => {
                if let Some(dest) = picker.choosing_for {
                    self.open_destination(i, dest);
                } else {
                    self.open_server(i);
                }
            }
            None => self.quick_nav = Some(picker),
        }
    }
}
