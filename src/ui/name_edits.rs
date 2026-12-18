//! Keep unfinished names out of saved settings and commit their links together.
use super::{app_settings, App};
use eframe::egui;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum NameTarget {
    Profile { server: String, id: String },
    Shared(String),
    Hook(usize),
}

pub(super) struct NameEdit {
    widget: egui::Id,
    target: NameTarget,
    before: String,
    after: String,
    visible: bool,
}

pub(super) fn begin_frame(edits: &mut [NameEdit]) {
    for edit in edits {
        edit.visible = false;
    }
}

/// The model keeps its last committed name while this box holds a draft.
pub(super) fn editor(ui: &mut egui::Ui, edits: &mut Vec<NameEdit>, target: NameTarget, name: &str, width: f32) -> egui::Response {
    let widget = super::theme::screen_id(("name-edit", &target));
    let pending = edits.iter_mut().find(|edit| edit.target == target);
    let mut text = pending.as_ref().map_or_else(|| name.to_string(), |edit| edit.after.clone());
    let hint = if matches!(target, NameTarget::Hook(_)) {
        "Name"
    } else {
        "Profile name"
    };
    let response = ui.add(
        egui::TextEdit::singleline(&mut text)
            .id(widget)
            .hint_text(hint)
            .desired_width(width),
    );
    if let Some(edit) = pending {
        edit.after = text;
        edit.visible = true;
    } else if response.gained_focus() || response.changed() {
        edits.push(NameEdit {
            widget,
            target,
            before: name.into(),
            after: text,
            visible: true,
        });
    }
    response
}

/// Actions on this row use a valid draft immediately, before the end-of-frame commit.
pub(super) fn proposed_name<'a>(edits: &'a [NameEdit], target: &NameTarget, name: &'a str) -> &'a str {
    let draft = edits
        .iter()
        .find(|edit| edit.target == *target)
        .map_or(name, |edit| edit.after.trim());
    if draft.is_empty() && !matches!(target, NameTarget::Hook(_)) {
        name
    } else {
        draft
    }
}

impl App {
    /// None finishes without waiting for focus. Autosave leaves empty drafts alone.
    pub(super) fn finish_name_edits(&mut self, ctx: Option<&egui::Context>, keep_empty: bool) {
        if self.name_edits.is_empty() {
            return;
        }
        let mut profile_changed = false;
        let mut app_changed = false;
        let mut invalid = false;
        let mut duplicate = false;
        let mut config = self.engine.config();
        self.name_edits.retain(|edit| {
            let after = edit.after.trim();
            if (keep_empty && after.is_empty())
                || (edit.visible && ctx.is_some_and(|ctx| ctx.memory(|memory| memory.has_focus(edit.widget))))
            {
                return true;
            }
            if !matches!(edit.target, NameTarget::Hook(_)) && after.is_empty() {
                invalid = true;
                return false;
            }
            if edit.before == after {
                return false;
            }
            match &edit.target {
                NameTarget::Profile { server, id } => {
                    let Some(profile) = config
                        .servers
                        .iter_mut()
                        .filter(|stored| stored.endpoint == *server)
                        .find_map(|stored| stored.dynamic_profiles.iter_mut().find(|p| p.id == *id && p.name == edit.before))
                    else {
                        return false;
                    };
                    after.clone_into(&mut profile.name);
                    profile_changed = true;
                }
                NameTarget::Shared(id) => {
                    let Some(profile) = config
                        .shared_profiles
                        .iter_mut()
                        .find(|profile| profile.id == *id && profile.name == edit.before)
                    else {
                        return false;
                    };
                    after.clone_into(&mut profile.name);
                    app_changed = true;
                }
                NameTarget::Hook(position) => {
                    if config.hooks.get(*position).is_none_or(|hook| hook.name != edit.before) {
                        return false;
                    }
                    // A name another link already has, ignoring case, would leave alerts ambiguous (delivery takes the first).
                    if !after.is_empty()
                        && config
                            .hooks
                            .iter()
                            .enumerate()
                            .any(|(i, other)| i != *position && crate::webhooks::same_hook_name(&other.name, after))
                    {
                        duplicate = true;
                        return false;
                    }
                    after.clone_into(&mut config.hooks[*position].name);
                    app_changed = true;
                    // A new link must never claim alerts that have no chosen link.
                    if !edit.before.is_empty() && after.is_empty() {
                        // A link with no name can't be chosen, so its alerts would fall back to the server's own link.
                        app_settings::switch_off_hook_alerts(&mut config, *position, &edit.before);
                        profile_changed = true;
                    } else if !edit.before.is_empty() {
                        app_settings::rename_hook(&mut config, *position, &edit.before, after);
                        profile_changed = true;
                    }
                }
            }
            false
        });
        drop(config);
        if invalid {
            self.engine
                .toast_only_with(crate::notices::Tone::Info, "Profile names cannot be empty. Kept the previous name.");
        }
        if duplicate {
            self.engine.toast_only_with(
                crate::notices::Tone::Info,
                "Another link already has that name (ignoring case). Kept the previous name.",
            );
        }
        if profile_changed || app_changed {
            self.live_status = None;
            match (profile_changed, app_changed) {
                (true, true) => self.touched(),
                (true, false) => self.profile_touched(),
                (false, true) => self.app_touched(),
                (false, false) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DynamicProfile, NamedHook, Server, SharedProfile};

    fn app(ctx: &egui::Context) -> App {
        let app = App::with_context(ctx, Some("unused.png".into()), None);
        app.engine.config().servers = vec![Server::default(), Server::default()];
        app
    }

    fn profile(server: usize) -> NameTarget {
        NameTarget::Profile {
            server: format!("server-{server}"),
            id: format!("profile-{server}"),
        }
    }

    fn edit(target: NameTarget, before: &str, after: &str) -> NameEdit {
        NameEdit {
            widget: egui::Id::unique(("name-edit", &target)),
            target,
            before: before.into(),
            after: after.into(),
            visible: true,
        }
    }

    fn set_profile(app: &App, server: usize, name: &str) {
        let mut config = app.engine.config();
        let id = format!("profile-{server}");
        let stored = &mut config.servers[server];
        stored.endpoint = format!("server-{server}");
        stored.dynamic_profiles = vec![DynamicProfile {
            id: id.clone(),
            name: name.into(),
            ..DynamicProfile::default()
        }];
        stored.dynamic_override_id = id.clone();
        stored.events[0].profile_ids = vec![id];
    }

    #[test]
    fn leaving_a_profile_page_finishes_its_links_even_if_the_removed_box_keeps_focus() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        set_profile(&app, 0, "Weekend");
        set_profile(&app, 1, "Weekend");
        app.live_status = Some((0, std::time::Instant::now(), vec!["Weekend".into()], None));
        let pending = edit(profile(0), "Weekend", "  Weekend rates  ");
        ctx.memory_mut(|memory| memory.request_focus(pending.widget));
        app.name_edits.push(pending);
        app.finish_name_edits(Some(&ctx), false);
        assert_eq!(
            app.engine.config().servers[0].dynamic_profiles[0].name,
            "Weekend",
            "typing must keep the committed name"
        );
        begin_frame(&mut app.name_edits);
        app.finish_name_edits(Some(&ctx), false);
        let config = app.engine.config();
        assert_eq!(config.servers[0].dynamic_profiles[0].name, "Weekend rates");
        assert_eq!(config.servers[0].dynamic_override_id, "profile-0");
        assert_eq!(config.servers[0].events[0].profile_ids, ["profile-0"]);
        assert_eq!(config.servers[1].dynamic_override_id, "profile-1");
        assert!(app.name_edits.is_empty() && app.engine.config_edit_due().is_some());
        assert!(
            app.live_status.is_none(),
            "a renamed profile must not leave its old name in the status card"
        );
    }

    #[test]
    fn focusing_an_earlier_link_does_not_replace_the_later_links_pending_rename() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        {
            let mut config = app.engine.config();
            config.hooks = vec![
                NamedHook {
                    name: "Earlier".into(),
                    ..NamedHook::default()
                },
                NamedHook {
                    name: "Later".into(),
                    ..NamedHook::default()
                },
            ];
            config.servers[0].alerts[0].hook = "Later".into();
            config.servers[1].alerts[0].hook = "Earlier".into();
        }
        app.name_edits.push(edit(NameTarget::Hook(1), "Later", " New later "));
        let earlier = edit(NameTarget::Hook(0), "Earlier", "New earlier");
        ctx.memory_mut(|memory| memory.request_focus(earlier.widget));
        app.name_edits.push(earlier);
        app.finish_name_edits(Some(&ctx), false);
        assert_eq!(app.engine.config().servers[0].alerts[0].hook, "New later");
        assert_eq!(app.engine.config().servers[1].alerts[0].hook, "Earlier");
        assert_eq!(app.name_edits.len(), 1);
        app.finish_name_edits(None, true);
        assert_eq!(app.engine.config().servers[1].alerts[0].hook, "New earlier");
        assert!(app.name_edits.is_empty());
    }

    #[test]
    fn a_link_cannot_take_a_name_another_link_has_ignoring_case() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.engine.config().hooks = vec![
            NamedHook {
                name: "Ops".into(),
                ..NamedHook::default()
            },
            NamedHook {
                name: "Players".into(),
                ..NamedHook::default()
            },
        ];
        app.engine.config().servers[0].alerts[0].hook = "Players".into();
        app.name_edits.push(edit(NameTarget::Hook(1), "Players", " ops "));
        app.finish_name_edits(None, false);
        assert_eq!(app.engine.config().hooks[1].name, "Players", "the duplicate name is refused");
        assert_eq!(app.engine.config().servers[0].alerts[0].hook, "Players");
        app.name_edits.push(edit(NameTarget::Hook(1), "Players", "Staff"));
        app.finish_name_edits(None, false);
        assert_eq!(app.engine.config().servers[0].alerts[0].hook, "Staff", "other names still rename");
    }

    #[test]
    fn blank_profile_drafts_never_reach_autosave_and_blur_keeps_the_old_name() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        set_profile(&app, 0, "Weekend");
        app.name_edits.push(edit(profile(0), "Weekend", " \t "));
        app.finish_name_edits(None, true);
        assert_eq!(app.name_edits.len(), 1);
        assert_eq!(app.engine.config().servers[0].dynamic_profiles[0].name, "Weekend");
        app.finish_name_edits(None, false);
        assert!(app.name_edits.is_empty());
        assert_eq!(app.engine.config().servers[0].dynamic_override_id, "profile-0");
        app.name_edits.push(edit(profile(0), "Weekend", "Weekend rates"));
        app.finish_name_edits(None, false);
        let config = app.engine.config();
        assert_eq!(config.servers[0].dynamic_profiles[0].name, "Weekend rates");
        assert_eq!(config.servers[0].dynamic_override_id, "profile-0");
        assert_eq!(config.servers[0].events[0].profile_ids, ["profile-0"]);
    }

    #[test]
    fn closing_finishes_a_cleared_link_name_after_autosave_preserved_it() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.engine.config().hooks = vec![NamedHook {
            name: "Staff".into(),
            ..NamedHook::default()
        }];
        app.engine.config().servers[0].alerts[0].hook = "Staff".into();
        app.name_edits.push(edit(NameTarget::Hook(0), "Staff", ""));
        app.finish_name_edits(None, true);
        assert_eq!(app.engine.config().hooks[0].name, "Staff");
        assert_eq!(app.engine.config().servers[0].alerts[0].hook, "Staff");
        app.finish_name_edits(None, false);
        assert!(app.engine.config().hooks[0].name.is_empty());
        assert!(app.engine.config().servers[0].alerts[0].hook.is_empty());
        assert!(!app.engine.config().servers[0].alerts[0].enabled, "no fallback to the server link");
    }

    #[test]
    fn shared_names_are_trimmed_and_blank_drafts_restore_the_committed_name() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.engine.config().shared_profiles = vec![SharedProfile {
            id: "shared".into(),
            name: "Rates".into(),
            ..SharedProfile::default()
        }];
        app.name_edits.push(edit(NameTarget::Shared("shared".into()), "Rates", " \n "));
        app.finish_name_edits(None, false);
        assert_eq!(app.engine.config().shared_profiles[0].name, "Rates");
        app.name_edits
            .push(edit(NameTarget::Shared("shared".into()), "Rates", " New rates "));
        app.finish_name_edits(None, false);
        assert_eq!(app.engine.config().shared_profiles[0].name, "New rates");
        assert_eq!(app.engine.config().shared_profiles[0].id, "shared");
    }

    #[test]
    fn row_actions_use_trimmed_drafts_and_keep_a_valid_profile_name() {
        let target = profile(0);
        let mut edits = vec![edit(target.clone(), "Weekend", "  New rates  ")];
        assert_eq!(proposed_name(&edits, &target, "Weekend"), "New rates");
        edits[0].after = "  ".into();
        assert_eq!(proposed_name(&edits, &target, "Weekend"), "Weekend");
        let target = NameTarget::Hook(0);
        let edits = vec![edit(target.clone(), "Staff", "  New staff  ")];
        assert_eq!(proposed_name(&edits, &target, "Staff"), "New staff");
    }

    #[test]
    fn a_new_link_does_not_claim_unset_alerts_and_stale_rows_are_ignored() {
        let ctx = egui::Context::default();
        let mut app = app(&ctx);
        app.engine.config().hooks = vec![NamedHook::default()];
        app.name_edits.push(edit(NameTarget::Hook(0), "", " Staff "));
        app.finish_name_edits(None, false);
        assert_eq!(app.engine.config().hooks[0].name, "Staff");
        assert!(app
            .engine
            .config()
            .servers
            .iter()
            .all(|server| server.alerts.iter().all(|alert| alert.hook.is_empty())));
        app.name_edits.push(edit(NameTarget::Hook(0), "Removed", "Wrong row"));
        app.finish_name_edits(None, false);
        assert_eq!(app.engine.config().hooks[0].name, "Staff");
    }

    #[test]
    fn name_editor_widget_ids_follow_screen_salt() {
        let ctx = egui::Context::default();
        let target = NameTarget::Hook(0);
        let draw = |salt: Option<egui::Id>| {
            let mut edits = Vec::new();
            let mut id = None;
            super::super::theme::set_screen_salt(salt);
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                id = Some(editor(ui, &mut edits, target.clone(), "Alerts", 180.0).id);
            });
            out.textures_delta.clear();
            super::super::theme::set_screen_salt(None);
            id.unwrap()
        };
        assert_ne!(draw(None), draw(Some(egui::Id::unique("host-a"))));
        assert_ne!(draw(Some(egui::Id::unique("host-a"))), draw(Some(egui::Id::unique("host-b"))));
    }
}
