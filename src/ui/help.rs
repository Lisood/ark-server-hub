//! In-app reference. The index and shortcuts come from the same articles as the reader.
use super::app_settings::{BOT_TAB, IMPORT_TAB, REMOTE_TAB, TABS, WEB_TAB};
use super::cli_tools::CLI_TAB;
use super::log_viewer::LOG_TAB;
use super::theme::*;
use super::{Page, NAV};
use eframe::egui::{self, RichText, Ui};
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub(super) enum Target {
    Tab(usize),
    General(&'static str),
    Server(Page, usize),
}

impl Target {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Tab(i) => TABS[i],
            Self::General(name) => name,
            Self::Server(page, 0) => {
                NAV.iter()
                    .flat_map(|(_, pages)| pages.iter())
                    .find(|(p, _, _)| *p == page)
                    .expect("Help points to a server page")
                    .1
            }
            Self::Server(page, tab) => super::quick_nav::tasks(page, false)[tab].0,
        }
    }

    pub(super) fn available(self, local: bool) -> bool {
        local || !matches!(self, Self::General("Storage locations" | "App updates"))
    }
}

/// The sections of General that Help points to.
#[cfg(test)]
pub(super) fn general_targets() -> impl Iterator<Item = &'static str> {
    GUIDES.iter().flat_map(|guide| guide.targets).filter_map(|target| match target {
        Target::General(name) => Some(*name),
        _ => None,
    })
}

struct Guide {
    group: &'static str,
    title: &'static str,
    lead: &'static str,
    steps: &'static [&'static str],
    note: &'static str,
    keywords: &'static str,
    targets: &'static [Target],
}

const GUIDES: &[Guide] = &[
    Guide {
        group: "Getting started",
        title: "Setting up a server",
        lead: "Create a map and check that it accepts connections before inviting players.",
        steps: &[
            "On the Server dashboard, choose Add server. Pick a name and map, then check the install folder.",
            "Give each server its own ports. Keep the generated admin password private. Check the values on Overview.",
            "Start the server. The first install can take longer while SteamCMD downloads the game files. Follow progress in Console.",
            "Once the server is running, try joining from the game. For players outside your network, forward the game UDP ports shown on Overview.",
        ],
        note: "Keep the RCON and web ports private. They give access to management tools.",
        keywords: "new first install join network firewall router",
        targets: &[Target::Server(Page::Overview, 0), Target::Server(Page::Console, 0)],
    },
    Guide {
        group: "Getting started",
        title: "Moving from another manager",
        lead: "Bring an existing installation into the Hub without two managers writing to the same files.",
        steps: &[
            "Stop the server and disable scheduled starts in the old manager. Back up its settings, the installation and any external cluster files.",
            "Under Import, select the ArkASM file or the ASADedicatedManager folder. For a single installation, choose Use a server already on this PC and pick its folder.",
            "Review paths, ports, passwords and mods. Check the backup folder and make a manual backup before the first start.",
        ],
        note: "Check the map, characters and transfers in game before retiring the old setup.",
        keywords: "migrate migration import save world",
        targets: &[Target::Tab(IMPORT_TAB)],
    },
    Guide {
        group: "Getting started",
        title: "Arranging the window",
        lead: "Keep the Hub in view and make it easy to read.",
        steps: &[
            "To keep the window on top of others, click the pin in the title bar. Click it again to let go.",
            "To make the text larger or smaller, open Display in General.",
            "To keep your public address off the screen, turn on Hide my public address in Display.",
            "To change what the server tabs and the title bar show, open Server list and title bar under Advanced in General.",
        ],
        note: "These settings are for this computer. They are not sent to a connected host.",
        keywords: "always on top pin pinned zoom size",
        targets: &[Target::General("Display"), Target::General("Server list and title bar")],
    },
    Guide {
        group: "Getting started",
        title: "Saving your changes",
        lead: "Most local settings save as you edit. Game and launch changes usually take effect at the next start.",
        steps: &[
            "Use Save for edits in Raw files and Game data. Resolve any validation messages before switching servers.",
            "When connected to another host, save your drafts to that host.",
            "For folder changes on the host, open Storage locations under Advanced in General, check the folders and choose Apply storage changes.",
        ],
        note: "Use Ctrl+K to find a page or setting by name. Check the selected server before editing.",
        keywords: "ini configuration preferences apply editor draft",
        targets: &[Target::General("Editor")],
    },
    Guide {
        group: "Getting started",
        title: "Changing game settings",
        lead: "See which values are yours and which the game decides, and give one back to the game.",
        steps: &[
            "Open Game settings and search for what you want to change, such as taming or harvest. Turn on Only what I changed to see just your own values.",
            "Game default means you haven’t set it, so the game decides. Type a value or use the switch to set your own. Choose Reset to go back to the game default.",
            "You can change or reset settings while the server runs. They wait for the next start. Choose See waiting changes to check them.",
            "To kick idle players, open Gameplay in Launch options and turn on Kick idle players. Idle time before a kick in Game settings does nothing without it. Destroy abandoned structures is there too.",
        ],
        note: "ARK can write its own values into the files when it starts, so a line you reset may come back with the game’s value.",
        keywords: "game default reset rates restart running wait undo afk idle kick destroy abandoned structures",
        targets: &[Target::Server(Page::GameSettings, 0), Target::Server(Page::Launch, 0)],
    },
    Guide {
        group: "Getting started",
        title: "Editing Game.ini and GameUserSettings.ini",
        lead: "Use Game settings for common changes. Open Raw files for custom keys, repeated entries or a closer look at what will change.",
        steps: &[
            "Choose the file. Use Outline to find a section or press Ctrl+F to search the text.",
            "Select a setting to inspect its value. Apply the change to your draft, then check Problems and Changes.",
            "Open Tools and check Next start for values the Hub manages. Save the file when you are ready.",
        ],
        note: "On the host, a save while the server runs waits for shutdown. Review any conflicting edits before starting again.",
        keywords: "ini editor keyboard find replace undo history inspect draft",
        targets: &[Target::Server(Page::GameSettings, 1), Target::Server(Page::Backups, 2)],
    },
    Guide {
        group: "Getting started",
        title: "Finding DLC settings",
        lead: "Open Game settings and choose an expansion under DLCs. On smaller windows, open Choose expansion.",
        steps: &[
            "Clear filters to see the groups. Use Ctrl+F to search all expansions by name, key or effect.",
            "For Scorched Earth, Aberration and Extinction equipment, check Bob’s Tall Tales. Find ships under Tides of Fortune and tokens under Genesis & Club ARK.",
            "Open the information button for units, accepted input and a source. Game default leaves the key out of the file.",
            "Reset this page affects the selected group only. Server-wide rules can apply across maps.",
        ],
        note: "The groups organize settings for the current server. Changing groups never switches your map or installs a DLC.",
        keywords: "lost colony bunker outpost bloodforge cryo hospital gacha titan cosmo armadoggo astraeos teleport valguero memorial hexagons shared rules",
        targets: &[Target::Server(Page::GameSettings, 0)],
    },
    Guide {
        group: "Getting started",
        title: "Configuring Dragontopia",
        lead: "In Game settings, select Dragontopia or search for it by name.",
        steps: &[
            "Set the duration and frequency of elemental island shutdowns. Leave them at Game default for the normal timing. Duration 0 keeps the island dangerous all the time, and frequency 0 keeps it safe.",
            "Enter whole numbers for the island, outpost and sky platform limits you want to change. Use Reset to go back to the game’s own limit.",
            "To prevent purchases and access to the Hexagon Store, open Gameplay in Launch options and turn on Disable the Hexagon Store.",
        ],
        note: "Game default leaves the limit out of Game.ini. Restart the server to apply changes.",
        keywords: "golden isles dragon trench nest attack defend generators shutdown DisableHexagonStore",
        targets: &[Target::Server(Page::GameSettings, 0), Target::Server(Page::Launch, 0)],
    },
    Guide {
        group: "Getting started",
        title: "Managing server plugins",
        lead: "On the Windows host, add plugins from ZIP files and manage them in one list. Maps that share an installation share its plugins.",
        steps: &[
            "Open Server plugins. If the card at the top says plugins need ArkAPI, stop the server and choose Install ArkAPI.",
            "Turn on Load plugins in that card. It starts off, so your plugins need you to turn it on.",
            "Choose Add plugin and pick a ZIP from a publisher you trust, or up to 16 ZIPs to update plugins you already have. Add new plugins one at a time. Back up its data first, including any external database.",
            "Choose Settings in a plugin’s row, edit the values and choose Save. Save for later keeps the changes until you open the plugin and choose Open and apply.",
            "Use the switch in the row to turn a plugin on or off. If maps are running, the Hub can warn players, stop them and start them again afterwards.",
            "Click a plugin’s row to open its page, where you can update, undo or remove it. Removed plugins keep a backup you can restore, copy out or delete.",
            "Changing a plugin’s DLL or PluginInfo.json by hand can block a start. Changing or deleting another file the Hub installed can block an update, switch or removal. If you made the changes, choose Use these files on the plugin’s page or in its menu. Check the files and deletions before confirming. Otherwise put the original files back.",
        ],
        note: "A plugin that is on can still fail to load. After a start, open Server plugins and look at its row. Check Console for errors.",
        keywords: "addon plugin dll config json arkapi install update disable enable rollback adopt zip version",
        targets: &[Target::Server(Page::ServerApi, 0), Target::Server(Page::Console, 0)],
    },
    Guide {
        group: "Running a cluster",
        title: "Startup queue and load limits",
        lead: "Start all can load several maps together. The maximum is a ceiling. The Hub decides when the next map can start.",
        steps: &[
            "In General, open Starting servers under Advanced and leave Manage startup load on. Maximum maps loading at once defaults to 12. Set it to 1 for strictly sequential loads.",
            "Leave room for Windows or Linux and other apps. Minimum available memory defaults to 4 GiB. Setting it to zero disables the memory check and keeps managed starts sequential.",
            "Check the dashboard for queue positions and the reason for a pause. While a map loads, the Hub spaces launches by at least 10 seconds and checks memory and CPU.",
            "In Logs, search for Start all to see elapsed time including queue waits, backups and downloads. Console shows each map’s own launch time.",
        ],
        note: "The Hub learns from past loads. Players online or an unknown player count can limit parallel starts. Logs flag maps that reach ready more than 15 minutes after Start all.",
        keywords: "staggered slow speed stuck ram adaptive parallel starting waiting performance",
        targets: &[Target::General("Starting servers")],
    },
    Guide {
        group: "Running a cluster",
        title: "Restarting without a long outage",
        lead: "With managed starts on, Restart all works in groups so later maps can stay online until their turn.",
        steps: &[
            "In General, check the warning countdown in Stopping servers under Advanced. Allow players time to save and leave.",
            "Under Restarting servers, choose Restart one server at a time if you need to limit disruption further.",
            "Use Restart for one map or Restart all for the group. Watch the dashboard to see which maps are still waiting.",
        ],
        note: "Each group can have its own warning period. Total maintenance time includes countdowns, saves and loads. Maps that share an installation must stop together for file updates.",
        keywords: "rolling downtime warning maintenance players stop",
        targets: &[Target::General("Restarting servers"), Target::Server(Page::Messages, 0)],
    },
    Guide {
        group: "Running a cluster",
        title: "Automatic server updates",
        lead: "The Hub can install game updates as it finds them and restart a running server.",
        steps: &[
            "Select a server and open Updates and crashes under Automation.",
            "Turn on Install game updates automatically and choose how often to check.",
            "Choose how long to warn players before the restart. Open Player messages, then Warnings, to review the countdowns for all servers.",
            "If the server loads plugins, an automatic update waits until ArkAPI supports the new game build. The bell says so and offers Update anyway.",
        ],
        note: "For updates only during scheduled restarts, leave automatic updates off and open Restarts & Events, then Restarts. Set what a mod update does under Mods.",
        keywords: "auto update countdown interval steam patch mods arkapi waiting",
        targets: &[Target::Server(Page::Updates, 0), Target::Server(Page::Mods, super::quick_nav::MOD_UPDATES)],
    },
    Guide {
        group: "Running a cluster",
        title: "Updating server files",
        lead: "Update all checks which maps need a newer build and gives priority to installations with nobody online.",
        steps: &[
            "In General, review Server updates under Advanced. If you use a shared download cache, make sure its drive has free space.",
            "Choose Update all on the dashboard. The Hub can prepare a compatible shared download for a public build while maps are still running.",
            "With Update one installation first ticked, the other servers wait until that one is ready for players.",
            "If the safety backup fails or the first installation doesn’t come up, Update all stops and the rest keep the old version. The bell says why.",
            "If an update is skipped, check Logs and Console. Look for another map using the same install folder before trying again.",
        ],
        note: "A shared download cache stores a copy of the game files. Sharing the actual install folder means every map using those files must be stopped to replace them.",
        keywords: "patch steamcmd steam build download network cache shared folder",
        targets: &[Target::General("Server updates")],
    },
    Guide {
        group: "Running a cluster",
        title: "Backups and restores",
        lead: "Make a recovery point before importing, changing mods or replacing a world.",
        steps: &[
            "Open Backups for the selected map and choose Back up now. Check that the new entry appears.",
            "Before restoring, check the map and backup time. Save a separate copy of anything you want to keep.",
            "Stop the server, choose the backup and review Restore. Start the map and verify the world in game.",
            "If the bell says a world shrank, its older backups are being kept. Restore one if the world was lost, or choose Keep the new world if you started it over.",
        ],
        note: "Back up external cluster transfer files separately. Restoring one world can leave shared transfer data out of sync.",
        keywords: "rollback save lost recover storage locations disk shrank",
        targets: &[Target::Server(Page::Backups, 0), Target::General("Storage locations")],
    },
    Guide {
        group: "Players and gameplay",
        title: "Bringing back a lost player",
        lead: "Find out what happened to a character and put it back from a backup.",
        steps: &[
            "Open Players, then Find a player. Search by name or ID and choose Check and restore. If the player vanished between maps, open Transfer details and fill in Came from and Went to.",
            "Choose Check now. It changes no files. Read Result, stop every server in the check, fix what is listed and choose Check again.",
            "Choose Test this backup. Review the player, server and backup time, then choose Restore this player.",
            "Start the server and check the player in game.",
        ],
        note: "To take the restore back, keep the servers stopped and choose Undo last restore in Backups before the player plays again. For a connected host, test the backup on its Backups page.",
        keywords: "survivor character missing vanished transfer restore profile",
        targets: &[Target::Server(Page::Players, 5), Target::Server(Page::Backups, 0)],
    },
    Guide {
        group: "Players and gameplay",
        title: "Changing rates with live settings",
        lead: "Run a temporary event without restarting every time a rate changes.",
        steps: &[
            "Open Live settings for the map. Turn on Use live settings and restart once.",
            "Set a multiplier such as x2 for double the usual rate. Use a timed profile for recurring days or a yearly event for specific dates.",
            "For a temporary change, apply an override. Choose End override now to return to the active schedule early.",
        ],
        note: "An override takes priority over scheduled profiles until it ends. Check for an active override if the expected rate has not changed.",
        keywords: "xp multiplier harvesting breeding event schedule profile",
        targets: &[Target::Server(Page::Live, 0)],
    },
    Guide {
        group: "Players and gameplay",
        title: "Managing the admin list",
        lead: "Decide who can use in-game administrator commands on each server.",
        steps: &[
            "Open Players, then Admins. Check the existing entries and keep a copy before handing the list to the Hub.",
            "Turn on Let this app manage the admin list. Review the player IDs and restart once.",
            "After that, allow about 30 seconds for the game to pick up an addition or removal.",
        ],
        note: "Check the host and map before replacing a list. Game admin access is separate from permission to control the Hub.",
        keywords: "administrator permissions whitelist players id",
        targets: &[Target::Server(Page::Players, 4)],
    },
    Guide {
        group: "Connections",
        title: "Using the web dashboard",
        lead: "Monitor maps from a browser or manage them from another device on your network.",
        steps: &[
            "On the host, open Web page. Set a password, enable Turn on the web page and choose Copy address.",
            "For another device, enable Let other devices on my network connect. Compare the certificate fingerprint with the one on the host before signing in.",
            "Open a map for details. Right-click a server row for actions, or use its menu button. Check Waiting for queued work.",
        ],
        note: "Give monitoring tools Watch only access. Use a VPN away from home and keep the web port closed on the router.",
        keywords: "https browser remote password network phone certificate context menu",
        targets: &[Target::Tab(WEB_TAB)],
    },
    Guide {
        group: "Connections",
        title: "Connecting another PC",
        lead: "Manage this PC's servers from Ark Server Hub on another PC.",
        steps: &[
            "On the PC that runs the servers, open Web page. Set a password of at least 12 characters, then turn on the web page and Let other devices on my network connect.",
            "Under Access keys on the same tab, make a key with Control access and copy it.",
            "In App settings, CLI and MCP, set each server to Control. New servers start Hidden, so their backups, stats and settings files stay closed to the other PC.",
            "On the other PC, choose the Hosts button in the title bar. Enter the address shown on the Web page tab and the access key, then choose Add and connect.",
            "Compare the connection fingerprint on both PCs. If it is the same, choose It matches, connect.",
        ],
        note: "Install folders, backup and cluster folders, extra launch options, firewall rules, tool access, ArkAPI and plugins stay on the PC that runs the servers. On a Linux host, make the access key with the command shown in Hosts.",
        keywords: "second pc remote host access key operator key fingerprint pair connect",
        targets: &[Target::Tab(WEB_TAB), Target::Tab(CLI_TAB)],
    },
    Guide {
        group: "Connections",
        title: "Connecting the Discord bot",
        lead: "Connect the bot to the Discord server where you want commands to work.",
        steps: &[
            "Create an application at discord.com/developers and copy its bot token into Discord bot. Enable Connect the bot.",
            "Once connected, choose Copy invite link. Open the link in a browser and invite the bot to your Discord server.",
            "Enter that server’s ID in the Hub. Review command permissions and choose Update slash commands.",
        ],
        note: "The bot ignores other Discord servers. Keep its token private and replace it if it has been shared.",
        keywords: "guild chat invite token slash commands",
        targets: &[Target::Tab(BOT_TAB)],
    },
    Guide {
        group: "Connections",
        title: "Using the remote console",
        lead: "Use Remote console to send commands to a server outside this Hub.",
        steps: &[
            "Check that RCON is enabled on the target server. Confirm its address, console port and password.",
            "Open Remote console and enter those details. Connect and try a read-only command such as ListPlayers.",
            "Check the selected destination before sending a saved command, especially if it affects players.",
        ],
        note: "Use the RCON port for commands. The game and web ports serve different purposes. Keep RCON on a trusted private network.",
        keywords: "rcon connection refused timeout commands",
        targets: &[Target::Tab(REMOTE_TAB)],
    },
    Guide {
        group: "Connections",
        title: "Command line and AI tools",
        lead: "Give a script or assistant access to only the servers it needs.",
        steps: &[
            "Open CLI and MCP and enable Let AI assistants and scripts connect.",
            "Choose which servers the tool can watch or control. Start with watch access for status checks.",
            "For an assistant, choose its setup button and paste the copied configuration into the assistant’s settings.",
        ],
        note: "Control access can affect running servers. Review the selected maps before enabling it.",
        keywords: "arkhub automation terminal script integration",
        targets: &[Target::Tab(CLI_TAB)],
    },
    Guide {
        group: "Troubleshooting",
        title: "ArkAPI download failures",
        lead: "ArkAPI downloads files for each game version. On a Windows host, a failed download can leave the server stuck while starting.",
        steps: &[
            "Look in Console for repeated download failures. Stop the server, open Server plugins and choose the ArkAPI tab.",
            "Under Download check, choose Check now. After a game update, the new files may not be published yet.",
            "If your server is safe without plugins, choose Start once without plugins. This is blocked while Version.dll is in the server’s Win64 folder.",
            "To keep plugins off for longer, turn off Load plugins when this server starts. Your plugins stay installed.",
        ],
        note: "The switch “If ArkAPI gets stuck, try once without plugins” lets the Hub do this by itself. Leave it off if your server relies on plugins for permissions or protections. If that start fails too, check Console and start the server yourself.",
        keywords: "plugin crash stuck windows loader cache cdn mirror recovery bypass",
        targets: &[Target::Server(Page::ServerApi, 0), Target::Server(Page::Console, 0)],
    },
    Guide {
        group: "Troubleshooting",
        title: "Updating the Hub",
        lead: "App updates change the manager. Use Server updates for game files.",
        steps: &[
            "On the host, open General and find App updates. To get beta versions, turn on Include test releases.",
            "Choose Check now. Read the release notes before you download an update, then choose when to restart. Game servers keep running.",
            "To go back to an earlier version, select Choose version. Stop the servers on this PC and copy your settings and backups first.",
        ],
        note: "If you manage servers on another PC, update the Hub on both.",
        keywords: "version upgrade downgrade github beta download manager",
        targets: &[Target::General("App updates")],
    },
    Guide {
        group: "Troubleshooting",
        title: "Sharing a problem report",
        lead: "Make a report someone else can use to reproduce the problem.",
        steps: &[
            "Record the Hub version, the time of the problem and which action you took. Describe what you expected and what happened.",
            "Filter Logs by source or text. For a map that will not start, check Console at the same time.",
            "Copy a short excerpt. Remove names, addresses, paths, player IDs, passwords and tokens from the text and any screenshots.",
        ],
        note: "Keep full logs, configuration files and backups private. They can contain credentials and player information.",
        keywords: "error bug diagnostics support crash logs",
        targets: &[Target::Tab(LOG_TAB)],
    },
];

#[derive(Clone, Default)]
struct Reader {
    query: String,
    selected: usize,
}

fn matches(query: &str) -> Vec<usize> {
    static INDEX: OnceLock<Vec<String>> = OnceLock::new();
    let index = INDEX.get_or_init(|| {
        GUIDES
            .iter()
            .map(|g| {
                [
                    g.group,
                    g.title,
                    g.lead,
                    &g.steps.join(" "),
                    g.note,
                    g.keywords,
                    &g.targets.iter().map(|target| target.name()).collect::<Vec<_>>().join(" "),
                ]
                .join(" ")
                .to_lowercase()
            })
            .collect()
    });
    let query = query.to_lowercase();
    index
        .iter()
        .enumerate()
        .filter_map(|(i, text)| query.split_whitespace().all(|term| text.contains(term)).then_some(i))
        .collect()
}

fn topics(ui: &mut Ui, results: &[usize], selected: &mut usize) {
    let mut group = "";
    for &i in results {
        let guide = &GUIDES[i];
        if guide.group != group {
            if !group.is_empty() {
                ui.add_space(10.0);
            }
            group = guide.group;
            ui.label(RichText::new(group).color(MUTED).strong());
        }
        let button = egui::Button::selectable(*selected == i, guide.title).wrap();
        if ui.add(button).clicked() {
            *selected = i;
        }
    }
}

fn article(ui: &mut Ui, guide: &Guide, local: bool, has_servers: bool) -> Option<Target> {
    let mut action = None;
    card(ui, |ui| {
        ui.label(RichText::new(guide.group).color(LINK).strong());
        ui.label(RichText::new(guide.title).heading().strong());
        ui.label(RichText::new(guide.lead).color(MUTED));
        ui.add_space(8.0);
        for (i, step) in guide.steps.iter().enumerate() {
            ui.horizontal_top(|ui| {
                pill(ui, &(i + 1).to_string(), ACCENT);
                ui.add(egui::Label::new(*step).wrap());
            });
            ui.add_space(6.0);
        }
        ui.separator();
        ui.add_space(4.0);
        ui.label(RichText::new(guide.note).color(LINK));
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            let mut first = true;
            for &target in guide.targets {
                if !target.available(local) || (!has_servers && matches!(target, Target::Server(..))) {
                    continue;
                }
                let look = if first { Look::Primary } else { Look::Plain };
                if ui.add(styled(&format!("Open {}", target.name()), look)).clicked() {
                    action = Some(target);
                }
                first = false;
            }
            if first {
                let hint = if guide.targets.iter().any(|t| matches!(t, Target::Server(..))) {
                    "Add a server to open these controls."
                } else {
                    "Open this section on the host computer."
                };
                ui.label(RichText::new(hint).color(MUTED));
            }
        });
    });
    action
}

pub(super) fn show(ui: &mut Ui, local: bool, has_servers: bool) -> Option<Target> {
    let id = ui.make_persistent_id("help-browser");
    let mut reader = ui.data_mut(|d| d.remove_temp::<Reader>(id)).unwrap_or_default();
    let previous = reader.selected;
    let changed = ui
        .horizontal(|ui| {
            let field = ui.add(
                search_field(&mut reader.query)
                    .desired_width((ui.available_width() - 100.0).clamp(100.0, 480.0))
                    .hint_text("Search guides by task, setting or symptom"),
            );
            let edited = spoken(field, "Search guides").changed();
            if ui.add_enabled(!reader.query.is_empty(), egui::Button::new("Clear")).clicked() {
                reader.query.clear();
                return true;
            }
            edited
        })
        .inner;
    let results = matches(&reader.query);
    let mut action = None;
    ui.add_space(6.0);
    if let Some(&first) = results.first() {
        if changed || !results.contains(&reader.selected) {
            reader.selected = first;
        }
        let count = if results.len() == 1 {
            "1 guide".to_owned()
        } else {
            format!("{} guides", results.len())
        };
        let wide = ui.available_width() >= 820.0;
        if !wide {
            egui::ComboBox::from_id_salt("guide-picker")
                .width(ui.available_width())
                .selected_text(format!("{count}   {}", GUIDES[reader.selected].title))
                .show_ui(ui, |ui| topics(ui, &results, &mut reader.selected));
            ui.add_space(4.0);
        }
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            if wide {
                ui.allocate_ui_with_layout(egui::vec2(292.0, height), egui::Layout::top_down(egui::Align::Min), |ui| {
                    card_title(ui, &count);
                    let mut list = egui::ScrollArea::vertical().id_salt("guide-list").auto_shrink(false);
                    if changed {
                        list = list.vertical_scroll_offset(0.0);
                    }
                    list.show(ui, |ui| topics(ui, &results, &mut reader.selected));
                });
            }
            let width = ui.available_width().min(800.0);
            ui.allocate_ui_with_layout(egui::vec2(width, height), egui::Layout::top_down(egui::Align::Min), |ui| {
                let mut page = egui::ScrollArea::vertical().id_salt("guide-article").auto_shrink(false);
                if changed || previous != reader.selected {
                    page = page.vertical_scroll_offset(0.0);
                }
                page.show(ui, |ui| action = article(ui, &GUIDES[reader.selected], local, has_servers));
            });
        });
    } else {
        card(ui, |ui| {
            card_title(ui, "No matching guides");
            ui.label("Try a shorter search such as “queue”, “backup” or “RCON”. Choose Clear to see all guides.");
        });
    }
    ui.data_mut(|d| d.insert_temp(id, reader));
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guide_opens_the_requested_tab_on_the_chosen_server() {
        use crate::ui::tests::{click_named, draw_headless, test_app};
        use crate::ui::{app_settings::HELP_TAB, View};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.view = View::AppSettings;
        app.tab = HELP_TAB;
        let size = egui::vec2(1100.0, 950.0);
        let mut draw = |ui: &mut Ui| app.draw(ui);
        for _ in 0..3 {
            draw_headless(&ctx, size, Vec::new(), &mut draw);
        }
        click_named(&ctx, size, "Search guides", &mut draw);
        draw_headless(&ctx, size, vec![egui::Event::Text("automatic server updates".into())], &mut draw);
        click_named(&ctx, size, "Open Mod updates", &mut draw);
        for _ in 0..3 {
            draw_headless(&ctx, size, Vec::new(), &mut draw);
        }
        click_named(&ctx, size, "Ragnarok Cluster, Server", &mut draw);
        assert!(app.view == View::Server(1) && app.page == Page::Mods && app.tab == 0);
    }

    #[test]
    fn search_finds_controls_and_limits_host_only_links() {
        assert!(matches("dragontopia trench")
            .iter()
            .any(|&i| matches!(GUIDES[i].targets[0], Target::Server(Page::GameSettings, 0))));
        assert!(matches("GameUserSettings.ini")
            .iter()
            .any(|&i| GUIDES[i].targets[0].name() == "Raw files"));
        assert!(matches("plugin rollback")
            .iter()
            .any(|&i| GUIDES[i].targets[0].name() == "Server plugins"));
        let found = matches("  maximum   QUEUE  ");
        assert_eq!(found.len(), 1);
        assert_eq!(GUIDES[found[0]].targets[0].name(), "Starting servers");
        for words in ["on top", "pin"] {
            assert!(matches(words).iter().any(|&i| GUIDES[i].title == "Arranging the window"), "{words}");
        }
        assert!(matches("not-a-real-setting").is_empty());
        for (i, guide) in GUIDES.iter().enumerate() {
            assert!(matches(guide.title).contains(&i));
            for &target in guide.targets {
                if let Target::Server(page, tab) = target {
                    assert!(tab < super::super::quick_nav::tasks(page, true).len().max(1));
                }
                assert!(target.available(true));
                assert_eq!(
                    target.available(false),
                    !matches!(target.name(), "Storage locations" | "App updates")
                );
            }
        }
    }
}
