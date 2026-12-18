//! The list of game settings shown on the Settings page.
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Float,
    Int,
    Text,
    Bool,
}

#[derive(Clone)]
pub struct Setting {
    pub group: &'static str,
    pub title: &'static str,
    pub file: &'static str,
    pub section: &'static str,
    pub key: &'static str,
    pub kind: Kind,
    pub default: &'static str,
    mode: Option<Play>,
}

/// Each supported INI section belongs to a single game file.
/// A blank default is valid for text fields such as the administrator list URL.
pub fn all() -> &'static [Setting] {
    static LIST: OnceLock<Vec<Setting>> = OnceLock::new();
    LIST.get_or_init(|| {
        include_str!("../assets/settings.tsv")
            .lines()
            .skip(1)
            .map(|line| {
                let mut fields = line.split('\t');
                let group = fields.next().expect("settings tab");
                let title = fields.next().expect("settings heading");
                let mode = match fields.next() {
                    Some("both") => None,
                    Some("pve") => Some(Play::Pve),
                    Some("pvp") => Some(Play::Pvp),
                    _ => panic!("Invalid game mode in {line}"),
                };
                let section = fields.next().expect("settings section");
                let file = match section {
                    "/script/shootergame.shootergamemode" => "Game.ini",
                    "ServerSettings" | "/script/shootergame.shootergameusersettings" => "GameUserSettings.ini",
                    _ => panic!("Invalid INI section in {line}"),
                };
                let key = fields.next().expect("settings key");
                let kind = match fields.next() {
                    Some("int") => Kind::Int,
                    Some("float") => Kind::Float,
                    Some("bool") => Kind::Bool,
                    Some("text") => Kind::Text,
                    _ => panic!("Invalid value type for {key}"),
                };
                let default = fields.next().unwrap_or_default();
                assert!(fields.next().is_none(), "Extra columns for {key}");
                Setting {
                    group,
                    title,
                    file,
                    section,
                    key,
                    kind,
                    default,
                    mode,
                }
            })
            .collect()
    })
}

/// The four per-stat creature multipliers. The Game data page's Dino stats chip edits them, all
/// twelve stats at once, so the Settings list leaves them out. Two places writing one key would
/// let a save from one undo the other's change.
pub const DINO_STAT_KEYS: [&str; 4] = [
    "PerLevelStatsMultiplier_DinoWild",
    "PerLevelStatsMultiplier_DinoTamed",
    "PerLevelStatsMultiplier_DinoTamed_Add",
    "PerLevelStatsMultiplier_DinoTamed_Affinity",
];

/// Only health (0) and melee damage (8) use non-unit creature multipliers.
pub fn dino_default(base: &str, index: usize) -> f64 {
    match (base, index) {
        ("PerLevelStatsMultiplier_DinoTamed", 0) => 0.2,
        ("PerLevelStatsMultiplier_DinoTamed", 8) => 0.17,
        ("PerLevelStatsMultiplier_DinoTamed_Add", 0 | 8) => 0.14,
        ("PerLevelStatsMultiplier_DinoTamed_Affinity", 0 | 8) => 0.44,
        _ => 1.0,
    }
}

/// Which kind of server a setting matters to, for the PvE and PvP filter.
#[derive(Clone, Copy, PartialEq)]
pub enum Play {
    Pve,
    Pvp,
}

/// Shared settings apply to both modes, even when their names contain no mode hint.
pub fn suits(setting: &Setting, play: Play) -> bool {
    setting.mode.is_none_or(|only| only == play)
}

/// `MaxPlayersPerTribe` -> `Max Players Per Tribe`, dropping a leading `b` flag prefix.
pub fn label(key: &str) -> String {
    let key = match key.strip_prefix('b') {
        Some(rest) if rest.starts_with(char::is_uppercase) => rest,
        _ => key,
    };
    let chars: Vec<char> = key.chars().collect();
    // shortcut: acronym split is a heuristic, fine for this fixed catalogue.
    let mut out = String::with_capacity(key.len() + 8);
    for (i, c) in chars.iter().enumerate() {
        let after_lower = i > 0 && !chars[i - 1].is_uppercase();
        let ends_acronym = i > 0 && chars[i - 1].is_uppercase() && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        if c.is_uppercase() && (after_lower || ends_acronym) {
            out.push(' ');
        }
        out.push(*c);
    }
    out.replace("Pv E", "PvE").replace("Pv P", "PvP")
}

/// The page tabs, in order, with the catalogue's group name for each.
pub const GROUPS: [(&str, &str); 8] = [
    ("world", "World"),
    ("survivors", "Survivors"),
    ("creatures", "Creatures"),
    ("nursery", "Nursery"),
    ("resources", "Resources"),
    ("building", "Building"),
    ("community", "Community"),
    ("transfers", "Transfers"),
];

pub const STATS: [&str; 12] = [
    "Health",
    "Stamina",
    "Torpidity",
    "Oxygen",
    "Food",
    "Water",
    "Temperature",
    "Weight",
    "Melee damage",
    "Speed",
    "Fortitude",
    "Crafting",
];

/// Readable name for a setting, including the numbered per-stat ones.
pub fn pretty(key: &str) -> String {
    let Some((base, rest)) = key.split_once('[') else {
        return label(key);
    };
    let index: usize = rest.trim_end_matches(']').parse().unwrap_or(usize::MAX);
    let stat = STATS.get(index).copied().unwrap_or("Stat");
    let who = match base {
        "PerLevelStatsMultiplier_Player" => "Player, per level",
        "PerLevelStatsMultiplier_DinoTamed" => "Tamed dino, per level",
        "PerLevelStatsMultiplier_DinoTamed_Add" => "Tamed dino, added on tame",
        "PerLevelStatsMultiplier_DinoTamed_Affinity" => "Tamed dino, from taming effectiveness",
        "PerLevelStatsMultiplier_DinoWild" => "Wild dino, per level",
        other => return format!("{} {stat}", label(other)),
    };
    format!("{who}: {stat}")
}

/// Plain-English help for the settings people change most.
pub fn hint(key: &str) -> Option<&'static str> {
    Some(match key {
        "XPMultiplier" => "How fast players and dinos gain experience. 2 means twice as fast.",
        "TamingSpeedMultiplier" => "How fast dinos tame. Higher is faster.",
        "HarvestAmountMultiplier" => "How much each hit on a resource gives.",
        "HarvestHealthMultiplier" => "How many hits a resource survives before it runs out.",
        "BabyMatureSpeedMultiplier" => "How fast baby dinos grow up. Higher is faster.",
        "EggHatchSpeedMultiplier" => "How fast eggs hatch. Higher is faster.",
        "MatingIntervalMultiplier" => "Wait between breeding. Lower means less waiting.",
        "BabyCuddleIntervalMultiplier" => "Time between imprint cuddles. Lower means more often.",
        "BabyImprintAmountMultiplier" => "How much each cuddle counts towards imprinting.",
        "DifficultyOffset" => "Scales the map's wild creature levels unless a difficulty override is active.",
        "OverrideOfficialDifficulty" => "Sets the difficulty directly. A value of 5 usually allows wild creatures up to level 150.",
        "MaxNumberOfPlayersInTribe" => "Largest tribe allowed. 0 means no limit.",
        "ItemStackSizeMultiplier" => "How many items fit in one stack.",
        "DayCycleSpeedScale" => "Speed of the whole day and night cycle.",
        "DayTimeSpeedScale" => "Speed of daytime only.",
        "NightTimeSpeedScale" => "Speed of night only.",
        "AdminListURL" => "Web link to a list of admin IDs. Use the Players page to have this app manage it.",
        "PlayerCharacterFoodDrainMultiplier" => "How fast players get hungry.",
        "PlayerCharacterWaterDrainMultiplier" => "How fast players get thirsty.",
        "DinoCharacterFoodDrainMultiplier" => "How fast dinos get hungry.",
        "PlayerDamageMultiplier" => "Damage players deal.",
        "PlayerResistanceMultiplier" => "Damage players take. Lower means tougher players.",
        "DinoDamageMultiplier" => "Damage dinos deal.",
        "DinoResistanceMultiplier" => "Damage dinos take. Lower means tougher dinos.",
        _ => return None,
    })
}

type Preset = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

/// One-click starting points, built only from settings in the catalogue.
pub const PRESETS: [Preset; 4] = [
    ("Official", "The game's normal rates", &[
        ("XPMultiplier", "1"), ("TamingSpeedMultiplier", "1"), ("HarvestAmountMultiplier", "1"),
        ("BabyMatureSpeedMultiplier", "1"), ("EggHatchSpeedMultiplier", "1"), ("MatingIntervalMultiplier", "1"),
    ]),
    ("Relaxed", "Double XP and harvesting, and triple taming, growing and hatching with half the wait between matings, for smaller groups", &[
        ("XPMultiplier", "2"), ("TamingSpeedMultiplier", "3"), ("HarvestAmountMultiplier", "2"),
        ("BabyMatureSpeedMultiplier", "3"), ("EggHatchSpeedMultiplier", "3"), ("MatingIntervalMultiplier", "0.5"),
    ]),
    ("Boosted", "Five times XP, taming and harvesting, and ten times growing and hatching with a tenth of the wait between matings, for busy players", &[
        ("XPMultiplier", "5"), ("TamingSpeedMultiplier", "5"), ("HarvestAmountMultiplier", "5"),
        ("BabyMatureSpeedMultiplier", "10"), ("EggHatchSpeedMultiplier", "10"), ("MatingIntervalMultiplier", "0.1"),
    ]),
    ("Hardcore", "Slower progress and a tougher world", &[
        ("XPMultiplier", "0.5"), ("TamingSpeedMultiplier", "0.5"), ("HarvestAmountMultiplier", "0.75"),
        ("BabyMatureSpeedMultiplier", "0.5"), ("EggHatchSpeedMultiplier", "0.5"), ("MatingIntervalMultiplier", "1.5"),
    ]),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_has_unique_keys_and_typed_defaults() {
        let mut keys = std::collections::HashSet::new();
        assert_eq!(all().len(), 149);
        for row in all() {
            assert!(!row.title.is_empty() && !row.key.is_empty());
            assert!(keys.insert(row.key.to_ascii_lowercase()), "duplicate {}", row.key);
            let valid = match row.kind {
                Kind::Float => row.default.parse::<f64>().is_ok_and(f64::is_finite),
                Kind::Int => row.default.parse::<i64>().is_ok(),
                Kind::Bool => matches!(row.default.to_ascii_lowercase().as_str(), "true" | "false"),
                Kind::Text => true,
            };
            assert!(valid, "invalid default for {}", row.key);
        }
    }

    #[test]
    fn each_heading_forms_one_block_and_tabs_follow_the_catalogue() {
        let mut headings = std::collections::HashSet::new();
        for block in all().chunk_by(|a, b| a.title == b.title) {
            assert!(headings.insert(block[0].title));
            assert!(block.iter().all(|s| s.group == block[0].group));
        }
        let tabs = all().chunk_by(|a, b| a.group == b.group).map(|chunk| chunk[0].group);
        assert!(tabs.eq(GROUPS.map(|(id, _)| id)));
    }

    #[test]
    fn labels_read_naturally() {
        assert_eq!(label("bDisableFriendlyFire"), "Disable Friendly Fire");
        assert_eq!(label("bPvEDisableFriendlyFire"), "PvE Disable Friendly Fire");
        assert_eq!(label("DisablePvEGamma"), "Disable PvE Gamma");
        assert_eq!(label("XPMultiplier"), "XP Multiplier");
        assert_eq!(label("AdminListURL"), "Admin List URL");
        assert_eq!(pretty("PerLevelStatsMultiplier_Player[8]"), "Player, per level: Melee damage");
    }

    #[test]
    fn creature_stats_have_one_home_and_keep_their_defaults() {
        assert!(all().iter().all(|s| !DINO_STAT_KEYS.iter().any(|k| s.key.starts_with(k))));
        for (base, health, melee) in [
            (DINO_STAT_KEYS[0], 1.0, 1.0),
            (DINO_STAT_KEYS[1], 0.2, 0.17),
            (DINO_STAT_KEYS[2], 0.14, 0.14),
            (DINO_STAT_KEYS[3], 0.44, 0.44),
        ] {
            for index in 0..STATS.len() {
                let expected = match index {
                    0 => health,
                    8 => melee,
                    _ => 1.0,
                };
                assert_eq!(dino_default(base, index), expected, "{base}[{index}]");
            }
        }
    }

    #[test]
    fn the_play_filter_excludes_only_the_other_modes_settings() {
        let find = |key: &str| all().iter().find(|s| s.key == key).unwrap();
        for key in ["bDisableFriendlyFire", "EnablePvPGamma", "DisableStructureDecayPvP"] {
            assert!(suits(find(key), Play::Pvp) && !suits(find(key), Play::Pve), "{key}");
        }
        for key in ["bPvEDisableFriendlyFire", "AllowFlyerCarryPvE", "DisableStructureDecayPvE"] {
            assert!(suits(find(key), Play::Pve) && !suits(find(key), Play::Pvp), "{key}");
        }
        for key in [
            "XPMultiplier",
            "BabyMatureSpeedMultiplier",
            "PlayerDamageMultiplier",
            "AdminListURL",
        ] {
            assert!(suits(find(key), Play::Pve) && suits(find(key), Play::Pvp), "{key}");
        }
    }

    #[test]
    fn presets_only_use_real_settings() {
        for (_, _, values) in PRESETS {
            assert!(values.iter().all(|(key, _)| all().iter().any(|s| s.key == *key)));
        }
    }

    /// Checked against https://ark.wiki.gg/wiki/Server_configuration
    #[test]
    fn settings_are_filed_where_the_game_reads_them() {
        const USER: (&str, &str) = ("GameUserSettings.ini", "ServerSettings");
        const CHAT: (&str, &str) = ("GameUserSettings.ini", "/script/shootergame.shootergameusersettings");
        const GAME: (&str, &str) = ("Game.ini", "/script/shootergame.shootergamemode");
        for (key, place) in [
            ("bChatShowSteamName", CHAT),
            ("DinoCharacterFoodDrainMultiplier", USER),
            ("PlayerCharacterFoodDrainMultiplier", USER),
            ("ClampItemSpoilingTimes", USER),
            ("bAllowPlatformSaddleMultiFloors", GAME),
            ("StructureDamageRepairCooldown", GAME),
            ("bUseCorpseLocator", GAME),
            ("PreventTribeAlliances", USER),
        ] {
            let found: Vec<_> = all().iter().filter(|s| s.key == key).map(|s| (s.file, s.section)).collect();
            assert_eq!(found, [place], "{key}");
        }
    }

    #[test]
    fn defaults_are_the_games_own() {
        let default = |key: &str| all().iter().find(|s| s.key == key).unwrap().default;
        assert_eq!(default("StructureDamageRepairCooldown"), "180");
        assert_eq!(default("bUseCorpseLocator"), "True");
        for key in ["PreventTribeAlliances", "ClampItemSpoilingTimes", "EnableCryoSicknessPVE"] {
            assert_eq!(default(key), "False", "{key}");
        }
        for stat in all().iter().filter(|s| s.key.starts_with("PlayerBaseStatMultipliers[")) {
            assert_eq!(stat.default, "1", "{}, as the Game data editor starts it", stat.key);
        }
    }
}
