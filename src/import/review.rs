//! What a folder already holds, for the owner to check before its server is added. Never a password.
use super::*;
use crate::launch;
use serde::{Deserialize, Serialize};
use std::io;

/// A world an install holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct World {
    pub map: String,
    pub bytes: u64,
    /// When the game last saved it, in seconds since 1970.
    pub saved: Option<i64>,
    /// The folder it lies in, beside those of the other maps.
    pub folder: String,
    /// The folder the game reads this map from, when the world lies in another one.
    pub wanted: Option<String>,
    /// The save folder it is in, when that isn't the one the server is set to use.
    pub save_folder: Option<String>,
}

/// What an install's own files say about it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct InstallFacts {
    /// The map its files settle. None when the owner has to choose it.
    pub map: Option<String>,
    /// Where that map was found, as shown beside it.
    pub map_note: String,
    /// One for each map, the last played first.
    pub worlds: Vec<World>,
    /// The name players see, when the files hold one.
    pub session_name: Option<String>,
    pub players: u32,
    pub players_found: bool,
    pub join_password: bool,
    /// Whether the files hold an admin password. Without one a new one is made.
    pub admin_password: bool,
    pub port: u16,
    /// Whether the files name that port. Otherwise it is only one that is free here.
    pub port_found: bool,
    pub rcon_port: u16,
    pub rcon_port_found: bool,
    pub rcon: bool,
    pub mods: usize,
    pub cluster: String,
    pub cluster_folder: String,
    /// The folder set for backups, which get one in it named after the map. Empty when none was set.
    pub backups: String,
    pub event: String,
    pub save_folder: String,
    pub auto_start: bool,
    pub webhook: bool,
}

impl InstallFacts {
    pub fn of(server: &Server) -> Self {
        Self {
            session_name: Some(server.session_name.trim().to_owned()).filter(|name| !name.is_empty()),
            players: server.max_players,
            join_password: !server.server_password.is_empty(),
            admin_password: !server.rcon_password.is_empty(),
            port: server.port,
            rcon_port: server.rcon_port,
            rcon: server.rcon_enabled,
            mods: server.mods.len(),
            cluster: server.cluster_id.trim().to_owned(),
            cluster_folder: server.cluster_dir.trim().to_owned(),
            backups: server.backup_dir.clone(),
            event: server.active_event.clone(),
            save_folder: launch::alt_save_folder(&server.extra_args).unwrap_or_default(),
            auto_start: server.auto_start,
            webhook: !server.webhook_url.is_empty(),
            ..Self::default()
        }
    }

    /// The world of `map` in the save folder `save`, or in the one the server is set to use.
    pub fn world(&self, map: &str, save: Option<&str>) -> Option<&World> {
        self.worlds
            .iter()
            .find(|world| world.map == map && world.save_folder.as_deref() == save)
    }

    /// Whether the owner has the last word on the map: the files name none, or name one that has no world where the
    /// server looks while there is one elsewhere.
    pub fn asks_map(&self) -> bool {
        self.map
            .as_ref()
            .is_none_or(|map| !self.worlds.is_empty() && self.world(map, None).is_none())
    }
}

/// An install found in a folder that holds several.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Install {
    pub name: String,
    pub folder: String,
    /// Whether a server in the Hub already uses it.
    pub taken: bool,
}

/// A map name that can go on a command line.
pub(crate) fn plain_map(map: &str) -> bool {
    !map.trim_end_matches("_WP").is_empty() && map.len() <= 64 && map.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Puts `server` on `map`. A mod map's number belongs to the map it came with.
pub(crate) fn set_map(server: &mut Server, map: &str) {
    if server.map != map {
        map.clone_into(&mut server.map);
        server.custom_map = !MAPS.contains(&map);
        server.map_mod = None;
    }
}

fn missing_ok<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

/// The worlds `server` holds: those where it is set to save, and those in another save folder, which only a start
/// script may name. A folder that can't be read is an error, or its world would seem not to be there.
pub(crate) fn worlds(server: &Server) -> io::Result<Vec<World>> {
    let saved = Path::new(&server.folder).join("ShooterGame").join("Saved");
    let own = launch::alt_save_folder(&server.extra_args).unwrap_or_else(|| launch::USUAL_SAVES.into());
    let mut found = worlds_in(&saved.join(&own), None)?;
    for folder in missing_ok(std::fs::read_dir(&saved))?.into_iter().flatten() {
        let folder = folder?;
        let name = folder.file_name().to_string_lossy().into_owned();
        let is = |other: &str| name == other || cfg!(windows) && name.eq_ignore_ascii_case(other);
        let usual = is(launch::USUAL_SAVES);
        if is(&own) || !usual && launch::OWN_FOLDERS.into_iter().any(is) {
            continue;
        }
        if missing_ok(std::fs::metadata(folder.path()))?.is_some_and(|at| at.is_dir()) {
            let name = if usual { launch::USUAL_SAVES } else { &name };
            // The game puts a world where it looks for it, so one that is elsewhere in there is only a copy.
            found.extend(
                worlds_in(&folder.path(), Some(name))?
                    .into_iter()
                    .filter(|world| world.wanted.is_none()),
            );
        }
    }
    // A blank save folder option puts a world straight in Saved. No option leads there, so it has to be moved.
    for mut world in worlds_in(&saved, None)? {
        if world.wanted.is_none() && !found.iter().any(|other| other.map == world.map && other.save_folder.is_none()) {
            world.wanted = Some(Path::new(&own).join(&world.folder).to_string_lossy().into_owned());
            found.push(world);
        }
    }
    found.sort_by(|a, b| b.saved.cmp(&a.saved).then_with(|| a.map.cmp(&b.map)));
    Ok(found)
}

/// The worlds in one save folder, one for each map. A world's file has its map's name; dated copies have dots in
/// theirs and are left out.
fn worlds_in(saves: &Path, save_folder: Option<&str>) -> io::Result<Vec<World>> {
    let mut found: Vec<World> = Vec::new();
    for folder in missing_ok(std::fs::read_dir(saves))?.into_iter().flatten() {
        let folder = folder?;
        // Followed when it is a link, as the game would.
        if !missing_ok(std::fs::metadata(folder.path()))?.is_some_and(|at| at.is_dir()) {
            continue;
        }
        let name = folder.file_name().to_string_lossy().into_owned();
        for file in missing_ok(std::fs::read_dir(folder.path()))?.into_iter().flatten() {
            let path = file?.path();
            let stem = path.file_stem().and_then(|stem| stem.to_str());
            let Some(stem) = stem.filter(|stem| plain_map(stem) && path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ark")))
            else {
                continue;
            };
            let Some(info) = missing_ok(std::fs::metadata(&path))?.filter(|info| info.is_file() && info.len() > 0) else {
                continue;
            };
            let map = MAPS
                .into_iter()
                .find(|known| cfg!(windows) && known.eq_ignore_ascii_case(stem))
                .unwrap_or(stem);
            let mut plain = Server::default();
            set_map(&mut plain, map);
            let usual = plain
                .saves_dir()
                .file_name()
                .map(|usual| usual.to_string_lossy().into_owned())
                .unwrap_or_default();
            let in_place = usual == name || cfg!(windows) && usual.eq_ignore_ascii_case(&name);
            let world = World {
                map: map.to_owned(),
                bytes: info.len(),
                saved: info
                    .modified()
                    .ok()
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|at| i64::try_from(at.as_secs()).ok()),
                folder: name.clone(),
                wanted: (!in_place).then_some(usual),
                save_folder: save_folder.map(str::to_owned),
            };
            // A copy kept elsewhere is not a second world. The one the game reads counts, or else the last played.
            match found.iter_mut().find(|other| other.map == world.map) {
                Some(other) if (world.wanted.is_none(), world.saved) > (other.wanted.is_none(), other.saved) => *other = world,
                Some(_) => {}
                None => found.push(world),
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TestDir;

    fn server(root: &TestDir) -> Server {
        Server {
            folder: root.join("Island").to_string_lossy().into_owned(),
            ..Server::default()
        }
    }

    fn save(server: &Server, folder: &str, file: &str, text: &str) {
        let folder = std::path::Path::new(&server.folder).join("ShooterGame").join("Saved").join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(file), text).unwrap();
    }

    fn maps(server: &Server) -> Vec<(String, Option<String>)> {
        let mut maps: Vec<_> = worlds(server).unwrap().into_iter().map(|world| (world.map, world.wanted)).collect();
        maps.sort();
        maps
    }

    #[test]
    fn worlds_are_named_by_their_file_and_copies_are_not_worlds() {
        let root = TestDir::new("worlds");
        let mut server = server(&root);
        assert!(worlds(&server).unwrap().is_empty(), "no saves yet");
        save(&server, "SavedArks/Ragnarok_WP", "Ragnarok_WP.ark", "world");
        // Dated copies, the game's own spare, an empty file and a player's files are no worlds.
        save(&server, "SavedArks/Ragnarok_WP", "Ragnarok_WP_21.12.2026_10.00.00.ark", "world");
        save(&server, "SavedArks/Ragnarok_WP", "Ragnarok_WP_AntiCorruptionBackup.bak", "world");
        save(&server, "SavedArks/Ragnarok_WP", "Valguero_WP.ark", "");
        save(&server, "SavedArks/Ragnarok_WP", "0002abc.arkprofile", "player");
        save(&server, "SavedArks/Ragnarok_WP - Copy", "Ragnarok_WP.ark", "older world");
        assert_eq!(maps(&server), [("Ragnarok_WP".into(), None)]);
        let world = worlds(&server).unwrap().remove(0);
        assert_eq!((world.bytes, world.folder.as_str()), (5, "Ragnarok_WP"));
        assert!(world.saved.is_some());
        // The save folder a launch option names is the server's own.
        save(&server, "Second/TheCenter_WP", "TheCenter_WP.ark", "world");
        server.extra_args = "?AltSaveDirectoryName=Second".into();
        let own: Vec<_> = worlds(&server)
            .unwrap()
            .into_iter()
            .filter(|world| world.save_folder.is_none())
            .map(|world| world.map)
            .collect();
        assert_eq!(own, ["TheCenter_WP"]);
    }

    #[test]
    fn a_world_in_another_save_folder_is_found_too() {
        let root = TestDir::new("other-saves");
        let mut server = server(&root);
        let found = |server: &Server| {
            let mut found: Vec<_> = worlds(server)
                .unwrap()
                .into_iter()
                .map(|world| (world.map, world.save_folder))
                .collect();
            found.sort();
            found
        };
        let is = |map: &str, folder: Option<&str>| (map.to_owned(), folder.map(str::to_owned));
        save(&server, "MyWorld/Ragnarok_WP", "Ragnarok_WP.ark", "world");
        // The game's own folders hold no worlds, and one where the game would not put it is a copy.
        save(&server, "Logs/Ragnarok_WP", "Ragnarok_WP.ark", "world");
        save(&server, "Copies/Monday", "Ragnarok_WP.ark", "world");
        assert_eq!(found(&server), [is("Ragnarok_WP", Some("MyWorld"))]);
        // The same map twice is two worlds.
        save(&server, "SavedArks/Ragnarok_WP", "Ragnarok_WP.ark", "old world");
        assert_eq!(found(&server), [is("Ragnarok_WP", None), is("Ragnarok_WP", Some("MyWorld"))]);
        server.extra_args = "?AltSaveDirectoryName=MyWorld".into();
        assert_eq!(found(&server), [is("Ragnarok_WP", None), is("Ragnarok_WP", Some("SavedArks"))]);
    }

    #[test]
    fn a_world_the_game_would_not_find_says_where_it_belongs() {
        let root = TestDir::new("stray");
        let server = server(&root);
        save(&server, "SavedArks/Old", "Ragnarok_WP.ark", "world");
        // A mod map's folder has no suffix, and neither has Club ARK's.
        save(&server, "SavedArks/Svartalfheim", "Svartalfheim_WP.ark", "world");
        save(&server, "SavedArks/BobsMissions", "BobsMissions_WP.ark", "world");
        assert_eq!(
            maps(&server),
            [
                ("BobsMissions_WP".into(), None),
                ("Ragnarok_WP".into(), Some("Ragnarok_WP".into())),
                ("Svartalfheim_WP".into(), None),
            ]
        );
    }

    #[test]
    fn a_world_straight_in_saved_says_where_it_belongs() {
        let root = TestDir::new("blank-saves");
        let server = server(&root);
        save(&server, "Ragnarok_WP", "Ragnarok_WP.ark", "world");
        let wanted = Path::new("SavedArks").join("Ragnarok_WP").to_string_lossy().into_owned();
        assert_eq!(maps(&server), [("Ragnarok_WP".into(), Some(wanted))]);
        // The one the game looks for comes first.
        save(&server, "SavedArks/Ragnarok_WP", "Ragnarok_WP.ark", "world");
        assert_eq!(maps(&server), [("Ragnarok_WP".into(), None)]);
    }

    #[test]
    fn a_saves_folder_that_cant_be_read_is_not_an_empty_one() {
        let root = TestDir::new("saves-unreadable");
        let server = server(&root);
        std::fs::create_dir_all(std::path::Path::new(&server.folder).join("ShooterGame").join("Saved")).unwrap();
        // A file where the folder belongs can't be listed, like one the account may not open.
        std::fs::write(
            std::path::Path::new(&server.folder)
                .join("ShooterGame")
                .join("Saved")
                .join("SavedArks"),
            "x",
        )
        .unwrap();
        assert!(worlds(&server).is_err());
    }

    #[test]
    fn choosing_another_map_leaves_the_old_mod_map_behind() {
        let mut server = Server {
            map: "Svartalfheim_WP".into(),
            custom_map: true,
            map_mod: Some(5),
            ..Server::default()
        };
        set_map(&mut server, "Svartalfheim_WP");
        assert_eq!(server.map_mod, Some(5));
        set_map(&mut server, "Ragnarok_WP");
        assert_eq!((server.custom_map, server.map_mod), (false, None));
        set_map(&mut server, "Amissa_WP");
        assert!(server.custom_map);
    }
}
