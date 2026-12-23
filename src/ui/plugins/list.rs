//! The toolbar and the list. Rows that need something from the owner come first and say so.
use super::*;

/// Same dimensions as a Mods row. Keep the scroll stride in sync with its 10 px margins, 1 px border and 2 px gap.
const BODY: f32 = 48.;
const ROW: f32 = BODY + 24.;
/// Fewer plugins than this fit on the page, so search and filters would only add clutter.
const SEARCH_FROM: usize = 7;

#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    All,
    On,
    Off,
    Attention,
}

impl Filter {
    pub(super) const OPTIONS: [(Self, &'static str); 4] = [
        (Self::All, "All"),
        (Self::On, "On"),
        (Self::Off, "Off"),
        (Self::Attention, "Needs attention"),
    ];
}

pub(super) enum Tool {
    Scan,
    Folder,
}

fn matches(p: &Plugin, query: &str) -> bool {
    query.is_empty() || p.name.to_lowercase().contains(query) || p.full_name.to_lowercase().contains(query)
}

/// The known plugins that aren't installed yet. ArkShop needs Permissions, so that one comes first.
fn missing(inventory: &Inventory) -> Vec<&'static plugin_feed::Source> {
    let have = |name: &str| inventory.plugins.iter().any(|p| !p.removed && p.name.eq_ignore_ascii_case(name));
    let mut sources: Vec<_> = plugin_feed::SOURCES.iter().filter(|source| !have(source.name)).collect();
    sources.sort_by_key(|source| source.name != "Permissions");
    sources
}

/// A key that presses the control with the keyboard is still down.
fn press_held(ui: &Ui) -> bool {
    ui.input(|i| i.key_down(egui::Key::Enter) || i.key_down(egui::Key::Space))
}

fn badge(ui: &mut Ui, p: &Plugin) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(40.), egui::Sense::hover());
    paint_badge(ui.painter(), rect, &p.name, p.enabled && !p.removed);
}

impl Manager {
    pub(super) fn toolbar(&mut self, ui: &mut Ui, scan: &Scan) -> Option<Tool> {
        let mut tool = None;
        let busy = self.busy_reason();
        ui.horizontal_wrapped(|ui| {
            if icon_button_if(ui, self.ready(), icon::ADD, "Add plugin", Look::Primary)
                .on_hover_text(format!(
                    "Choose a plugin ZIP. If you already have the plugin, this updates it. Choose up to {} ZIPs to update together.",
                    plugins::MAX_UPDATES
                ))
                .on_disabled_hover_text(busy.unwrap_or_default())
                .clicked()
            {
                self.choose(ui.ctx(), None, None);
            }
            if icon_button_if(
                ui,
                self.ready() && self.checking.is_none() && self.checkable(&scan.inventory),
                icon::UPDATE,
                "Check for updates",
                Look::Plain,
            )
            .on_hover_text("Looks up the newest version numbers online. Nothing is downloaded.")
            .on_disabled_hover_text(
                busy.or(self.checking.is_some().then_some(WAIT))
                    .unwrap_or("The Hub can check ArkShop and Permissions. For other plugins, look at the page you got them from."),
            )
            .clicked()
            {
                self.check_updates(ui.ctx(), &scan.inventory);
            }
            let more = egui::containers::menu::MenuButton::new("More").config(menu_config());
            let (more, menu) = more.ui(ui, |ui| {
                if menu_item(ui, "Open plugins folder") {
                    tool = Some(Tool::Folder);
                }
                if menu_item_if(ui, self.job.is_none(), "Scan again", WAIT) {
                    tool = Some(Tool::Scan);
                }
                self.automatic_item(ui, &scan.inventory);
                for source in missing(&scan.inventory) {
                    if menu_item(ui, &format!("Get {} (web page)", source.name)) {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(source.releases));
                    }
                }
            });
            let more = spoken(more, "More for plugins");
            if menu.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                more.request_focus();
            }
            if self.job.is_some() {
                self.job_progress_ui(ui);
            } else if self.checking.is_some() || !self.checked_at.is_empty() {
                rest_of_line(ui, |ui| self.check_summary(ui));
            }
        });
        tool
    }

    /// The one thing worth saying about a plugin in the list.
    pub(super) fn status(&self, p: &Plugin) -> Option<(&'static str, egui::Color32)> {
        if p.removed {
            return None;
        }
        if !p.warnings.is_empty() {
            return Some(("Needs fixing", WARN));
        }
        let report = self.reports.get(&p.name).copied();
        match report {
            Some("Failed") => return Some(("Didn't load", WARN)),
            Some("Dependency missing") => return Some(("Needs another plugin", WARN)),
            Some(other) if other != "Loaded" => return Some(("Check log", WARN)),
            _ if p.crash_marker => return Some(("Check log", WARN)),
            _ => {}
        }
        if !p.staged.is_empty() {
            return Some(("Settings waiting", ACCENT));
        }
        if self.available(p).is_some() || self.newer_source(p) {
            return Some(("Newer version", ACCENT));
        }
        report.map(|_| ("Loaded", GOOD))
    }

    fn attention(&self, p: &Plugin) -> bool {
        self.status(p).is_some_and(|(_, colour)| colour != GOOD)
    }

    fn passes(&self, filter: Filter, p: &Plugin) -> bool {
        match filter {
            Filter::All => true,
            Filter::On => p.enabled,
            Filter::Off => !p.enabled,
            Filter::Attention => self.attention(p),
        }
    }

    pub(super) fn rebuild_list(&mut self, inventory: &Inventory) {
        let query = self.query.trim().to_lowercase();
        let mut rows: Vec<usize> = (0..inventory.plugins.len())
            .filter(|&i| {
                let p = &inventory.plugins[i];
                !p.removed && matches(p, &query) && self.passes(self.filter, p)
            })
            .collect();
        // The inventory is already A to Z, and this keeps that order within each half.
        rows.sort_by_key(|&i| !self.attention(&inventory.plugins[i]));
        self.filtered = Some(rows.into());
        self.count(inventory);
    }

    /// The numbers on the filters. Rows stay where they are, and any that now need attention join at the end.
    fn count(&mut self, inventory: &Inventory) {
        self.recount = false;
        if self.filter == Filter::Attention {
            let query = self.query.trim().to_lowercase();
            let mut rows = self.filtered.as_deref().unwrap_or_default().to_vec();
            for (i, p) in inventory.plugins.iter().enumerate() {
                if !p.removed && !rows.contains(&i) && matches(p, &query) && self.attention(p) {
                    rows.push(i);
                }
            }
            self.filtered = Some(rows.into());
        }
        self.counts = Filter::OPTIONS.map(|(filter, _)| {
            let listed = inventory.plugins.iter().filter(|p| !p.removed);
            listed.filter(|p| self.passes(filter, p)).count()
        });
    }

    /// Whether the list shows its search box and filters.
    fn searchable(&self, inventory: &Inventory) -> bool {
        inventory.plugins.len() >= SEARCH_FROM || !self.query.is_empty() || self.filter != Filter::All
    }

    /// The plugins in the order the list draws them, and the removed ones among them that match the search.
    fn shown(&self, inventory: &Inventory) -> (Vec<usize>, Vec<usize>) {
        let query = self.query.trim().to_lowercase();
        let removed: Vec<usize> = if self.filter == Filter::All {
            (0..inventory.plugins.len())
                .filter(|&i| inventory.plugins[i].removed && matches(&inventory.plugins[i], &query))
                .collect()
        } else {
            Vec::new()
        };
        let unfolded = if self.show_removed || self.searching_all() {
            removed.as_slice()
        } else {
            &[]
        };
        let rows = self.filtered.iter().flat_map(|rows| rows.iter()).chain(unfolded).copied().collect();
        (rows, removed)
    }

    /// A search looks through removed plugins too, so their backups can be found by name.
    fn searching_all(&self) -> bool {
        !self.query.trim().is_empty() && self.filter == Filter::All
    }

    pub(super) fn installed(&mut self, ui: &mut Ui, inventory: &Inventory) {
        if inventory.plugins.is_empty() {
            section(
                ui,
                "No plugins yet",
                "Download a plugin ZIP from its publisher, then choose Add plugin or drop the ZIP here.",
                |ui| {
                    ui.colored_label(MUTED, "Plugins run code on this PC. Only add ones you trust.");
                    ui.horizontal_wrapped(|ui| {
                        for source in missing(inventory) {
                            let note = if source.name == "ArkShop" { " (needs Permissions)" } else { "" };
                            ui.hyperlink_to(format!("Get {}{note}", source.name), source.releases);
                        }
                    });
                },
            );
            return;
        }
        if self.filtered.is_none() {
            self.rebuild_list(inventory);
        } else if self.recount {
            self.count(inventory);
        }
        let idle = self.job.is_none();
        if self.drill {
            let current = inventory.plugins.iter().find(|p| self.selected.as_ref() == Some(&p.name));
            let keys = idle && ui.is_enabled();
            let find = keys && self.searchable(inventory) && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F));
            let back = keys && escaped(ui.ctx());
            let mut pressed = false;
            ui.horizontal_wrapped(|ui| {
                pressed = icon_button_if(ui, idle, icon::CHEVRON_LEFT, "Back to plugins", Look::Plain)
                    .on_disabled_hover_text(WAIT)
                    .clicked();
                self.job_progress_ui(ui);
            });
            if let Some(plugin) = current.filter(|_| !find && !back && !pressed) {
                if idle {
                    let rows = self.shown(inventory).0;
                    let at = rows.iter().position(|&i| inventory.plugins[i].name == plugin.name);
                    if let Some(next) = list_move(ui, false, rows.len(), at) {
                        self.selected = Some(inventory.plugins[rows[next]].name.clone());
                        ui.ctx().request_repaint();
                    }
                }
                ui.add_enabled_ui(idle, |ui| self.details(ui, inventory, plugin));
                return;
            }
            self.drill = false;
            self.rebuild_list(inventory);
        }
        ui.add_enabled_ui(idle, |ui| self.list(ui, inventory));
    }

    fn list(&mut self, ui: &mut Ui, inventory: &Inventory) {
        let mut changed = false;
        let mut searching = false;
        let mut open_match = false;
        if self.searchable(inventory) {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.;
                let search = spoken(
                    ui.add(
                        search_field(&mut self.query)
                            .desired_width(202.)
                            .id(egui::Id::unique(("plugin-search", &self.root)))
                            .hint_text("Find a plugin    Ctrl+F"),
                    ),
                    "Find a plugin",
                );
                find_focus(ui, &search);
                searching = search.has_focus();
                open_match = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                changed |= search.changed();
                for ((filter, label), count) in Filter::OPTIONS.into_iter().zip(self.counts) {
                    if filter != Filter::All && count == 0 && self.filter != filter {
                        continue;
                    }
                    if chip(ui, self.filter == filter, &format!("{label}  {count}")) {
                        self.filter = filter;
                        changed = true;
                    }
                }
            });
        }
        if changed {
            self.rebuild_list(inventory);
        }
        let rows = self.filtered.clone().unwrap_or_default();
        let (shown, removed) = self.shown(inventory);
        let found = self.searching_all();
        if shown.is_empty() && (removed.is_empty() || self.filter != Filter::All) {
            ui.label("No plugins match.");
            if ui.button("Show all plugins").clicked() {
                self.query.clear();
                self.filter = Filter::All;
                self.filtered = None;
            }
            return;
        }
        let previous = shown
            .iter()
            .position(|&i| self.selected.as_ref() == Some(&inventory.plugins[i].name));
        let next = list_move(ui, searching, shown.len(), previous);
        if next.is_some() {
            self.cursor_visible = true;
        } else if changed || ui.input(|i| i.pointer.any_pressed()) {
            self.cursor_visible = false;
        }
        if let Some(row) = next.or_else(|| (previous.is_none() && !shown.is_empty()).then_some(0)) {
            self.selected = Some(inventory.plugins[shown[row]].name.clone());
        }
        // The row F3 stopped at also opens when no control has the keyboard and nothing is open over the page.
        open_match |= self.cursor_visible
            && self.refocus.is_none()
            && ui.is_enabled()
            && ui.memory(|m| m.focused().is_none() && m.top_modal_layer().is_none())
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if open_match && !shown.is_empty() {
            self.drill = true;
            ui.ctx().request_repaint();
        }
        let total = shown.len() + usize::from(!removed.is_empty());
        // Only plugin rows need the full card height. Use the same offsets for search and scrolling.
        let stride = ROW + ui.spacing().item_spacing.y;
        let top = |i: usize| i as f32 * stride - if i > rows.len() { ROW - BUTTON_HEIGHT } else { 0. };
        let height = (ui.clip_rect().bottom() - ui.cursor().top() - 12.).max(ROW * 2.);
        let mut area = egui::ScrollArea::vertical()
            .id_salt("plugin-list")
            .max_height(height)
            .auto_shrink(false);
        if let Some(row) = next.or_else(|| changed.then_some(previous.unwrap_or(0))) {
            let row = row + usize::from(row >= rows.len());
            area = area.vertical_scroll_offset((top(row) - height * 0.45).max(0.));
        }
        area.show_viewport(ui, |ui, view| {
            ui.set_min_height((top(total) - ui.spacing().item_spacing.y).max(0.));
            let first = ((view.min.y / stride) as usize).min(total);
            let end = ((view.max.y / stride).ceil() as usize + 1).min(total);
            ui.add_space(top(first));
            ui.skip_ahead_auto_ids(first);
            for i in first..end {
                if i == rows.len() {
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), BUTTON_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Min),
                        |ui| {
                            ui.set_min_height(BUTTON_HEIGHT);
                            if found {
                                ui.strong(format!("Removed plugins ({})", removed.len()));
                                return;
                            }
                            let verb = if self.show_removed { "Hide" } else { "Show" };
                            let text = format!("{verb} removed plugins ({})", removed.len());
                            if ui
                                .button(text)
                                .on_hover_text("The Hub keeps a backup of each plugin you remove.")
                                .on_disabled_hover_text(WAIT)
                                .clicked()
                            {
                                self.show_removed = !self.show_removed;
                            }
                        },
                    );
                    continue;
                }
                let at = shown[i - usize::from(i > rows.len())];
                let p = &inventory.plugins[at];
                let highlight = (searching || self.cursor_visible) && self.selected.as_ref() == Some(&p.name);
                // A folder can hold two copies of one plugin, and each row needs an id of its own.
                let copy = at > 0 && inventory.plugins[at - 1].name == p.name;
                ui.push_id((&p.name, copy), |ui| {
                    // The frame adds its own gap. More spacing would make rows taller than ROW.
                    ui.spacing_mut().item_spacing.y = 0.;
                    crate::ui::mods::row_frame(ui, !p.enabled || p.removed, |ui| self.row(ui, inventory, p, highlight));
                });
            }
        });
        // The change is done and the switch's row is out of view, so the keyboard has nothing to go back to.
        if ui.is_enabled() && self.wanted.is_none() && !press_held(ui) {
            self.refocus = None;
        }
    }

    fn row(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin, highlight: bool) {
        let status = self.status(p);
        let sound = p.warnings.is_empty() && !p.removed;
        let ready = self.ready() && inventory.warnings.is_empty() && sound;
        let busy = self.busy_reason().unwrap_or_default();
        let mut open = false;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), BODY),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_min_height(BODY);
                // It only senses clicks, so the row stays one stop for the Tab key.
                let (rect, chevron) = ui.allocate_exact_size(egui::vec2(16., BODY), egui::Sense::CLICK);
                open |= chevron.on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    icon::CHEVRON_RIGHT,
                    egui::FontId::proportional(scale::BODY),
                    MUTED,
                );
                if sound {
                    self.switch_button(ui, inventory, p, ready);
                    if ui.available_width() >= 394. && !p.configs.is_empty() {
                        open |= self.settings_button(ui, p, ready);
                    }
                } else {
                    let text = if p.removed { "Restore or delete" } else { "Fix" };
                    open |= spoken(ui.button(text), &format!("{text} {}", p.name))
                        .on_disabled_hover_text(busy)
                        .clicked();
                }
                let identity = ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), BODY),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        badge(ui, p);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.;
                            ui.set_width(ui.available_width());
                            // Without a status the two lines are shorter, so this keeps them in the middle.
                            if status.is_none() {
                                ui.add_space(4.);
                            }
                            let colour = if highlight {
                                ACCENT
                            } else if p.enabled && !p.removed {
                                TEXT
                            } else {
                                MUTED
                            };
                            ui.add(
                                egui::Label::new(egui::RichText::new(&p.name).color(colour).strong())
                                    .selectable(false)
                                    .truncate(),
                            );
                            let version = egui::RichText::new(version_label(&p.version)).color(MUTED).size(scale::SMALL);
                            let version = egui::Label::new(version).selectable(false).truncate();
                            if let Some((text, colour)) = status {
                                ui.horizontal(|ui| {
                                    ui.set_height(22.);
                                    pill(ui, text, colour);
                                    ui.add(version);
                                });
                            } else {
                                ui.add(version);
                            }
                        });
                    },
                );
                let state = if p.removed {
                    "Removed"
                } else if p.enabled {
                    "On"
                } else {
                    "Off"
                };
                let mut label = format!("{}, version {}, {state}", p.name, version(&p.version));
                if let Some((text, _)) = status {
                    label.push_str(&format!(", {text}"));
                }
                let response = spoken(
                    ui.interact(identity.response.rect, ui.scope_id().with("details"), egui::Sense::click()),
                    &label,
                )
                .on_hover_text("Update, undo, remove and details")
                .on_disabled_hover_text(busy)
                .on_hover_cursor(egui::CursorIcon::PointingHand);
                if response.has_focus() || highlight {
                    ui.painter().rect_stroke(
                        response.rect.expand(3.),
                        5.,
                        egui::Stroke::new(1., ACCENT),
                        egui::StrokeKind::Inside,
                    );
                }
                open |= response.clicked();
            },
        );
        if open {
            self.selected = Some(p.name.clone());
            self.drill = true;
            self.cursor_visible = false;
            ui.ctx().request_repaint();
        }
    }

    /// Opens the plugin's settings. True when it has several files, so its page has to offer the choice.
    pub(super) fn settings_button(&mut self, ui: &mut Ui, p: &Plugin, ready: bool) -> bool {
        let clicked = spoken(
            ui.add_enabled(ready && !p.configs.is_empty(), styled("Settings", Look::Plain)),
            &format!("Settings for {}", p.name),
        )
        .on_disabled_hover_text(if p.configs.is_empty() {
            "This plugin has no settings file yet. Some plugins create one the first time they load."
        } else {
            self.busy_reason().unwrap_or("Fix the problem first.")
        })
        .clicked();
        let [file] = p.configs.as_slice() else { return clicked };
        if clicked {
            self.selected = Some(p.name.clone());
            self.open_file(ui.ctx(), p.name.clone(), file.clone(), p.staged.contains(file));
        }
        false
    }

    pub(super) fn switch_button(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin, ready: bool) {
        let mut on = p.enabled;
        let action = if on { "Turn off" } else { "Turn on" };
        let allowed = ready && (!p.essential || !on) && p.staged.is_empty();
        let why = if p.essential && p.enabled {
            "This server is set to require this plugin, so it stays on."
        } else if !p.staged.is_empty() {
            "Open Settings first, then apply or discard the changes you saved for later."
        } else {
            "Fix the problem first."
        };
        let response = ui
            .add_enabled_ui(allowed, |ui| switch(ui, &mut on, &format!("{action} {}", p.name)))
            .inner
            .on_hover_text(if p.enabled {
                "On. Turning it off also stops anything it does, such as permissions, points or protection."
            } else {
                "Off. Turn it on to load it the next time the server starts."
            })
            .on_disabled_hover_text(self.busy_reason().unwrap_or(why));
        // While the key that used the switch is still down, its repeats would switch the plugin straight back.
        let done = allowed && self.wanted.is_none() && !press_held(ui);
        if done && self.refocus.take_if(|name| *name == p.name).is_some() && ui.memory(|m| m.focused().is_none()) {
            response.request_focus();
        }
        if response.changed() {
            self.refocus = response.has_focus().then(|| p.name.clone());
            // Plugins installed by hand can be switched too: the engine records them first.
            let mut known = inventory.clone();
            for plugin in &mut known.plugins {
                plugin.managed |= plugin.enabled && plugin.warnings.is_empty();
            }
            let (name, enabled) = (p.name.clone(), !p.enabled);
            match plugins::switch_group(&known, &name, enabled) {
                Ok(names) if names.len() > 1 => self.wanted = Some(Action::SwitchGroup { name, names, enabled }),
                Ok(_) => self.wanted = Some(Action::SetEnabled { name, enabled }),
                Err(error) => self.error = error,
            }
        }
    }
}
