//! The list of game settings shown on the Settings page.
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Float,
    Int,
    Text,
    Bool,
}

/// Special input formats shared by the guided controls, raw inspector and diagnostics.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    Standard,
    Count,
    CountOrMinusOne,
    Scale,
    Positive,
    Fraction,
    Ammo,
    Clock,
    Names,
}

impl Domain {
    fn for_setting(group: &str, key: &str, kind: Kind) -> Self {
        match key {
            "WorldBossKingKaijuSpawnTime" => Self::Clock,
            "ValgueroMemorialEntries" => Self::Names,
            "YoungIceFoxDeathCooldown" | "ArmadoggoDeathCooldown" => Self::Positive,
            "EnemyAccessBunkerHPThreshold" => Self::Fraction,
            "MaxCosmoWeaponAmmo" => Self::Ammo,
            "LimitReplicatorsPerSaddle"
            | "LimitCloningChambersInRangeNum"
            | "LimitCloningChambersInTribeNum"
            | "NumGachasPerTribeForPenalty"
            | "MaxHexagonsToAward" => Self::CountOrMinusOne,
            "RecallBeaconCreaturesPerPlayer" | "LimitGeneratorsNum" | "MaxTributeDinos" | "MaxTributeItems" => Self::Count,
            _ if is_dlc(group) && kind == Kind::Int => Self::Count,
            _ if is_dlc(group) && kind == Kind::Float => Self::Scale,
            _ => Self::Standard,
        }
    }

    fn guidance(self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Self::Count => ("Whole number · 0–2,147,483,647", "Enter a whole number from 0 to 2,147,483,647."),
            Self::CountOrMinusOne => (
                "Whole number · −1 to 2,147,483,647",
                "Enter -1 or a whole number from 0 to 2,147,483,647.",
            ),
            Self::Positive => ("Seconds > 0", "Enter a duration greater than zero in seconds."),
            Self::Fraction => ("Fraction · 0–1", "Enter a number from 0 to 1, such as 0.25 for 25%."),
            Self::Ammo => ("Number ≥ 0 or −1", "Enter -1 for level scaling or a nonnegative capacity."),
            Self::Clock => ("Time · HH:MM:SS", "Use a 24-hour time from 00:00:00 to 23:59:59."),
            Self::Names => (
                "Names · Ada;Sam;",
                "Separate names with semicolons and leave out spaces, as in Ada;Sam;",
            ),
            Self::Standard | Self::Scale => return None,
        })
    }
}

#[derive(Clone)]
pub struct Setting {
    pub group: &'static str,
    pub title: &'static str,
    pub file: &'static str,
    pub section: &'static str,
    pub key: &'static str,
    pub kind: Kind,
    pub domain: Domain,
    pub default: &'static str,
    pub help: Guidance,
    pub label: String,
    default_text: String,
    search: String,
    mode: Option<Play>,
}

/// Per-setting provenance shared across guided controls, insertion, inspection and diagnostics.
/// Unknown source, build, date and default facts remain `None` / absent instead of being guessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Provenance {
    pub source: Option<&'static str>,
    pub reference: Option<&'static str>,
    pub applicable_build: Option<&'static str>,
    pub evidence_date: Option<&'static str>,
    pub note: Option<&'static str>,
    pub documented_default: bool,
}

impl Provenance {
    pub const UNDOCUMENTED: Self = Self {
        source: None,
        reference: None,
        applicable_build: None,
        evidence_date: None,
        note: Some("Behaviour not documented."),
        documented_default: false,
    };

    pub fn source_label(&self) -> &'static str {
        self.source.unwrap_or("Not documented")
    }

    pub fn build_label(&self) -> &'static str {
        self.applicable_build.unwrap_or("Not documented")
    }

    pub fn evidence_date_label(&self) -> &'static str {
        self.evidence_date.unwrap_or("Not documented")
    }

    pub fn default_policy(&self) -> &'static str {
        if self.documented_default {
            "Without this line the game uses its own default."
        } else {
            "No reliable source gives the game’s own value. Without this line the game decides."
        }
    }

    pub fn summary_line(&self) -> String {
        format!(
            "Source: {}   Tested build: {}   Evidence date: {}{}{}",
            self.source_label(),
            self.build_label(),
            self.evidence_date_label(),
            if self.note.is_some() { "   " } else { "" },
            self.note.unwrap_or_default()
        )
    }
}

impl Setting {
    /// Structured provenance for this setting. Keep observations pinned to the exact
    /// keys exercised by the drill; a new setting in the same group must not inherit them.
    pub fn provenance(&self) -> Provenance {
        let source_name = self.reference_name();
        let source = (source_name != "Not documented").then_some(source_name);
        let (applicable_build, evidence_date, note) = match self.key {
            "ElementalIslandShutdownDurationMultiplier"
            | "ElementalIslandShutdownFrequencyMultiplier"
            | "MaxActiveDTGoldIslands"
            | "MaxActiveDTDragonNestOutposts"
            | "MaxActiveDTTrenchDragonNestOutposts"
            | "MaxActiveDTAttackOutposts"
            | "MaxActiveDTDefendOutposts"
            | "LimitSkyPlatformGeneratorsPerTribe" => (
                Some("ASA 103.5 (build 27513674)"),
                Some("19 Dec 2026"),
                Some("Saved after shutdown. Gameplay effect unverified."),
            ),
            "HexagonRewardMultiplier" | "MaxHexagonsToAward" | "MaxHexagonsPerCharacter" | "bDisableGenesisMissions" => {
                (None, None, Some("DevKit reference only. Live ASA behaviour unverified."))
            }
            _ => (None, None, None),
        };
        Provenance {
            source,
            reference: self.help.reference,
            applicable_build,
            evidence_date,
            note,
            documented_default: !self.unknown_default(),
        }
    }

    /// Keep observations pinned to the exact keys exercised by the drill. A new
    /// setting in the same group must not inherit evidence from that test.
    pub fn evidence(&self) -> &'static str {
        match self.key {
            "ElementalIslandShutdownDurationMultiplier"
            | "ElementalIslandShutdownFrequencyMultiplier"
            | "MaxActiveDTGoldIslands"
            | "MaxActiveDTDragonNestOutposts"
            | "MaxActiveDTTrenchDragonNestOutposts"
            | "MaxActiveDTAttackOutposts"
            | "MaxActiveDTDefendOutposts"
            | "LimitSkyPlatformGeneratorsPerTribe" => {
                "Saved after shutdown on ASA 103.5 (build 27513674), 19 Dec 2026. Gameplay effect unverified."
            }
            "HexagonRewardMultiplier" | "MaxHexagonsToAward" | "MaxHexagonsPerCharacter" | "bDisableGenesisMissions" => {
                "DevKit reference only. ASA build and test date not documented."
            }
            _ => "ASA build and test date not documented.",
        }
    }

    pub fn reference_name(&self) -> &'static str {
        self.help
            .reference
            .and_then(|url| url.strip_prefix("https://"))
            .and_then(|s| s.split('/').next())
            .filter(|s| !s.is_empty())
            .unwrap_or("Not documented")
    }

    /// No reliable source gives the value the game uses without this line, or they disagree.
    /// Empty text, as for an admin list address, is a known default.
    pub fn unknown_default(&self) -> bool {
        self.default.is_empty() && (self.kind != Kind::Text || self.domain == Domain::Names)
    }

    /// The game's own value in the words a sentence uses, such as `1` or `on`. None when it isn't known.
    pub fn default_words(&self) -> Option<&'static str> {
        match self.default {
            "" if self.unknown_default() => None,
            "" => Some("empty"),
            _ if self.kind != Kind::Bool => Some(self.default),
            on if on.eq_ignore_ascii_case("true") => Some("on"),
            _ => Some("off"),
        }
    }

    /// Whether two values of this setting are one number to the game, which reads decimals as 32-bit floats and
    /// writes 0.3 back as 0.300000012.
    pub fn same_number(&self, a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9 || self.kind == Kind::Float && a as f32 == b as f32
    }

    pub fn default_label(&self) -> &str {
        &self.default_text
    }

    /// The editor's input domain, separate from game or provider recommendations.
    pub fn input_label(&self) -> &'static str {
        if let Some((label, _)) = self.domain.guidance() {
            return label;
        }
        match self.kind {
            Kind::Int => "Whole number",
            Kind::Float => "Number ≥ 0",
            Kind::Bool => "Switch · True / False",
            Kind::Text => "Single line of text",
        }
    }

    pub fn input_error(&self) -> &'static str {
        if let Some((_, error)) = self.domain.guidance() {
            return error;
        }
        match self.kind {
            Kind::Int => "Enter a whole number.",
            Kind::Float => "Enter a finite number of 0 or more, such as 1.5.",
            Kind::Bool => "Use True or False.",
            Kind::Text => "Enter a single line of text.",
        }
    }

    pub fn matches_search(&self, lower: &str) -> bool {
        lower.split_whitespace().all(|word| self.search.contains(word))
    }
}

/// Each supported INI section belongs to a single game file.
/// A default is what the game uses without the line. Values a server wrote into its own new file come first (see
/// the test `defaults_match_what_a_server_wrote`). Then https://ark.wiki.gg/wiki/Server_configuration counts, with its
/// tables of stats for the ones counted per stat, and after it the game's patch notes. Each of those only as long as
/// https://hypernatrema.com/ark/browse/settings, read from the DevKit, gives no other value. Leave the default blank
/// when they disagree or none gives one.
pub fn all() -> &'static [Setting] {
    static LIST: OnceLock<Vec<Setting>> = OnceLock::new();
    LIST.get_or_init(|| {
        let guidance = guidance();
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
                let help = guidance[key];
                // Build the index once. Insert and Outline both search on every visible frame.
                let label = pretty(key);
                let domain = Domain::for_setting(group, key, kind);
                let search = [
                    group,
                    GROUPS.iter().find(|(id, _)| *id == group).expect("known group").1,
                    match group {
                        "bobs" => "dlc bob's tall tales",
                        "genesis" => "dlc clubark",
                        _ if is_dlc(group) => "dlc",
                        _ => "",
                    },
                    key,
                    title,
                    &label,
                    file,
                    section,
                    help.description,
                    help.values.unwrap_or(""),
                ]
                .join("\n")
                .to_ascii_lowercase();
                let mut setting = Setting {
                    domain,
                    label,
                    default_text: String::new(),
                    help,
                    search,
                    group,
                    title,
                    file,
                    section,
                    key,
                    kind,
                    default,
                    mode,
                };
                setting.default_text = setting
                    .default_words()
                    .map_or_else(|| "Game default unknown".into(), |value| format!("Game default: {value}"));
                setting
            })
            .collect()
    })
}

/// Look up a catalogue entry by file, section and key without matching wrong sections.
pub fn find(file: &str, section: &str, key: &str) -> Option<&'static Setting> {
    all()
        .iter()
        .find(|s| s.file.eq_ignore_ascii_case(file) && s.section.eq_ignore_ascii_case(section) && s.key.eq_ignore_ascii_case(key))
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
    let camel = key.contains(char::is_uppercase);
    // shortcut: acronym split is a heuristic, fine for this fixed catalogue.
    let mut out = String::with_capacity(key.len() + 8);
    for (i, c) in chars.iter().enumerate() {
        let after_lower = i > 0 && !chars[i - 1].is_uppercase();
        let ends_acronym = i > 0 && chars[i - 1].is_uppercase() && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        if c.is_uppercase() && (after_lower || ends_acronym) {
            out.push(' ');
        }
        // Only for names like `noTributeDownloads`: a plugin's own `vip` or `secret-name` stays as written.
        out.push(if i == 0 && camel { c.to_ascii_uppercase() } else { *c });
    }
    out.replace("Pv E", "PvE").replace("Pv P", "PvP")
}

/// The page tabs, in order, with the catalogue's group name for each.
pub const GROUPS: [(&str, &str); 17] = [
    ("world", "World"),
    ("survivors", "Survivors"),
    ("creatures", "Creatures"),
    ("nursery", "Nursery"),
    ("resources", "Resources"),
    ("building", "Building"),
    ("community", "Community"),
    ("transfers", "Transfers"),
    ("dragontopia", "Dragontopia"),
    ("lostcolony", "Lost Colony"),
    ("extinction", "Extinction"),
    ("bobs", "Bob’s Tall Tales"),
    ("genesis", "Genesis & Club ARK"),
    ("tides", "Tides of Fortune"),
    ("valguero", "Valguero"),
    ("astraeos", "Astraeos"),
    ("shared_dlc", "Shared rules"),
];

pub const DLC_START: usize = 8;

pub fn is_dlc(group: &str) -> bool {
    GROUPS[DLC_START..].iter().any(|(id, _)| *id == group)
}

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
    match key {
        "ElementalIslandShutdownDurationMultiplier" => return "Shutdown duration multiplier".into(),
        "ElementalIslandShutdownFrequencyMultiplier" => return "Shutdown frequency multiplier".into(),
        "MaxActiveDTGoldIslands" => return "Golden Isles".into(),
        "MaxActiveDTDragonNestOutposts" => return "Dragon nest outposts".into(),
        "MaxActiveDTTrenchDragonNestOutposts" => return "Trench dragon nest outposts".into(),
        "MaxActiveDTAttackOutposts" => return "Attack outposts".into(),
        "MaxActiveDTDefendOutposts" => return "Defend outposts".into(),
        "LimitSkyPlatformGeneratorsPerTribe" => return "Sky platform generators per tribe".into(),
        "MaxActiveOutposts" => return "Active outposts".into(),
        "MaxActiveCityOutposts" => return "City outposts".into(),
        "MaxActiveResourceCaches" => return "Resource caches".into(),
        "OutpostSigilRewardMultiplier" => return "Sigil rewards".into(),
        "LimitBunkersPerTribe" => return "Limit bunkers per tribe".into(),
        "LimitBunkersPerTribeNum" => return "Bunkers per tribe".into(),
        "MinDistanceBetweenBunkers" => return "Minimum spacing".into(),
        "AllowBunkersInPreventionZones" => return "Allow bunkers in restricted zones".into(),
        "AllowBunkerModulesInPreventionZones" => return "Allow modules in restricted zones".into(),
        "AllowBunkerModulesAboveGround" => return "Allow modules above ground".into(),
        "AllowRidingDinosInsideBunkers" => return "Allow riding inside bunkers".into(),
        "AllowDinoAIInsideBunkers" => return "Allow creature AI inside bunkers".into(),
        "EnemyAccessBunkerHPThreshold" => return "Enemy access at remaining health".into(),
        "BunkerUnderHPThresholdDmgMultiplier" => return "Damage below the health threshold".into(),
        "CryoHospitalHoursToRegenHP" => return "Health recovery (hours)".into(),
        "CryoHospitalHoursToRegenFood" => return "Food recovery (hours)".into(),
        "CryoHospitalHoursToDrainTorpor" => return "Torpor drain (hours)".into(),
        "CryoHospitalMatingCooldownReduction" => return "Mating cooldown reduction".into(),
        "BloodforgeReinforceExtraDurability" => return "Added durability".into(),
        "BloodforgeReinforceResourceCostMultiplier" => return "Resource cost multiplier".into(),
        "BloodforgeReinforceSpeedMultiplier" => return "Reinforcement speed".into(),
        "YoungIceFoxDeathCooldown" => return "Return delay (seconds)".into(),
        "WorldBossKingKaijuSpawnTime" => return "Daily spawn time".into(),
        "ForceGachaUnhappyInCaves" => return "Make Gachas unhappy in caves".into(),
        "NumGachasPerTribeForPenalty" => return "Gachas before slowdown".into(),
        "GachasOverTribeLimitPenalty" => return "Feeding interval multiplier".into(),
        "MaxTrainCars" => return "Cars per train".into(),
        "OverrideSecondsUntilBuriedTreasureAutoReveals" => return "Treasure reveal delay (seconds)".into(),
        "AllowTeslaCoilCaveBuildingPVP" => return "Allow Tesla coils in PvP caves".into(),
        "MaxCosmoWeaponAmmo" => return "Cosmo web ammo capacity".into(),
        "CosmoWeaponAmmoReloadAmount" => return "Cosmo ammo per reload".into(),
        "ArmadoggoDeathCooldown" => return "Armadoggo return delay (seconds)".into(),
        "BaseHexagonRewardMultiplier" => return "Base mission rewards".into(),
        "HexagonCostMultiplier" => return "Store prices".into(),
        "HexagonRewardMultiplier" => return "Hexagon reward multiplier".into(),
        "MaxHexagonsPerCharacter" => return "Hexagons per character".into(),
        "MaxHexagonsToAward" => return "Hexagons per award".into(),
        "bDisableGenesisMissions" => return "Disable Genesis missions".into(),
        "MaxAnchoredVesselsInRange" => return "Anchored ships in range".into(),
        "AnchoredVesselCheckRadius" => return "Anchor check radius".into(),
        "NeedsPowerToActivateAquaticCompartments" => return "Require power to activate".into(),
        "ValgueroMemorialEntries" => return "Names on the memorial".into(),
        "UseAstraeosTraversalBuff" => return "Enable biome teleport".into(),
        "DisableBurrowDecayTimers" => return "Prevent Burrowbuck burrow decay".into(),
        "AllowVariantDinoPacks" => return "Allow mixed variant packs".into(),
        "IgnorePVPMountedWeaponryRestrictions" => return "Allow mounted weapons in PvP".into(),
        "PreventTemplateOnSaddle" => return "Block building templates on saddles".into(),
        "LimitReplicatorsPerSaddle" => return "Tek replicators per saddle".into(),
        "LimitCloningChambersRange" => return "Cloning chamber check radius".into(),
        "LimitCloningChambersInRangeNum" => return "Cloning chambers in range".into(),
        "LimitCloningChambersInTribeNum" => return "Cloning chambers per tribe".into(),
        "TribeTowerBonusMultiplier" => return "PvP buff multiplier".into(),
        "AllowThirdPersonPlayer" => return "Allow third-person view".into(),
        "RecallBeaconCountdownMultiplier" => return "Recall countdown multiplier".into(),
        "RecallBeaconCreaturesPerPlayer" => return "Creatures per player".into(),
        "PreventOfflinePvP" => return "Protect offline tribes".into(),
        "PreventOfflinePvPInterval" => return "Delay before protection (seconds)".into(),
        "LimitGeneratorsNum" => return "Generators in range".into(),
        "LimitGeneratorsRange" => return "Generator check radius".into(),
        "WirelessCraftingRangeOverride" => return "Wireless crafting range".into(),
        "MaxTributeDinos" => return "Stored creatures".into(),
        "MaxTributeItems" => return "Stored items".into(),
        "KickIdlePlayersPeriod" => return "Idle time before a kick (seconds)".into(),
        _ => {}
    }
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

/// Static help never incorporates an operator's values. Only the catalogue supplies links.
#[derive(Clone, Copy)]
pub struct Guidance {
    pub description: &'static str,
    pub values: Option<&'static str>,
    pub reference: Option<&'static str>,
}

fn guidance() -> std::collections::HashMap<&'static str, Guidance> {
    let mut entries = std::collections::HashMap::new();
    for row in [
        include_str!("../assets/help-players.tsv"),
        include_str!("../assets/help-creatures.tsv"),
        include_str!("../assets/help-server.tsv"),
        include_str!("../assets/help-dlc.tsv"),
    ]
    .iter()
    .flat_map(|table| table.lines())
    {
        let mut fields = row.split('\t');
        let key = fields.next().expect("help key");
        let description = fields.next().expect("setting description");
        let values = fields.next().filter(|&s| s != "-");
        let reference = fields.next().filter(|s| s.starts_with("https://"));
        assert!(fields.next().is_none(), "Extra guidance columns for {key}");
        assert!(
            entries
                .insert(
                    key,
                    Guidance {
                        description,
                        values,
                        reference
                    }
                )
                .is_none(),
            "Duplicate help for {key}"
        );
    }
    entries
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
    fn evidence_is_limited_to_the_tested_dragontopia_keys() {
        let verified: Vec<_> = all().iter().filter(|s| s.evidence().contains("27513674")).collect();
        assert_eq!(verified.len(), 8);
        assert!(verified
            .iter()
            .all(|s| s.group == "dragontopia" && s.evidence().contains("Gameplay effect unverified")));
        assert_eq!(all().iter().filter(|s| s.evidence().starts_with("DevKit")).count(), 4);
        assert!(all()
            .iter()
            .all(|s| !s.reference_name().is_empty() && !s.reference_name().contains('/')));
    }

    #[test]
    fn provenance_pins_build_and_date_to_recorded_evidence_and_preserves_unknowns() {
        let with_build: Vec<_> = all().iter().filter(|s| s.provenance().applicable_build.is_some()).collect();
        let with_date: Vec<_> = all().iter().filter(|s| s.provenance().evidence_date.is_some()).collect();
        assert_eq!(with_build.len(), 8);
        assert_eq!(with_date.len(), 8);
        for s in &with_build {
            let p = s.provenance();
            assert_eq!(s.group, "dragontopia", "{}", s.key);
            assert_eq!(p.source, Some("hypernatrema.com"));
            assert_eq!(p.applicable_build, Some("ASA 103.5 (build 27513674)"));
            assert_eq!(p.evidence_date, Some("19 Dec 2026"));
            assert!(p.note.is_some_and(|n| n.contains("Gameplay effect unverified")));
            assert_eq!(p.documented_default, !s.unknown_default());
        }

        let devkit: Vec<_> = all()
            .iter()
            .filter(|s| s.provenance().note.is_some_and(|n| n.starts_with("DevKit")))
            .collect();
        assert_eq!(devkit.len(), 4);
        for s in devkit {
            let p = s.provenance();
            assert_eq!(p.source, Some("hypernatrema.com"));
            assert_eq!(p.applicable_build, None);
            assert_eq!(p.evidence_date, None);
            assert_eq!(p.build_label(), "Not documented");
            assert_eq!(p.evidence_date_label(), "Not documented");
        }

        let no_source = all().iter().find(|s| s.key == "bChatShowSteamName").unwrap();
        let p = no_source.provenance();
        assert_eq!(p.source, None);
        assert_eq!(p.reference, None);
        assert_eq!(p.source_label(), "Not documented");
        assert_eq!(p.build_label(), "Not documented");
        assert_eq!(p.evidence_date_label(), "Not documented");

        let no_default: Vec<_> = all().iter().filter(|s| !s.provenance().documented_default).collect();
        assert_eq!(no_default.len(), 26);
        for key in ["MaxDifficulty", "bDisableDinoDecayClaiming", "ForceAllowCaveFlyers"] {
            assert!(
                no_default.iter().any(|s| s.key == key),
                "{key}: no server file, DevKit page or wiki gives one"
            );
        }
        assert!(no_default
            .iter()
            .all(|s| { s.unknown_default() && s.default.is_empty() && s.provenance().default_policy().starts_with("No reliable source") }));
        assert!(
            all()
                .iter()
                .find(|s| s.key == "AdminListURL")
                .unwrap()
                .provenance()
                .documented_default
        );

        assert_eq!(Provenance::UNDOCUMENTED.source_label(), "Not documented");
        assert_eq!(Provenance::UNDOCUMENTED.build_label(), "Not documented");
        assert_eq!(Provenance::UNDOCUMENTED.evidence_date_label(), "Not documented");
        const { assert!(!Provenance::UNDOCUMENTED.documented_default) };

        assert_eq!(
            find("gameusersettings.ini", "serversettings", "harvestamountmultiplier").map(|s| s.key),
            Some("HarvestAmountMultiplier")
        );
        assert!(find("GameUserSettings.ini", "Custom", "HarvestAmountMultiplier").is_none());
        assert!(find("Game.ini", "/script/shootergame.shootergamemode", "CustomUnknownKey").is_none());
    }

    #[test]
    fn guidance_covers_the_catalogue_and_searches_effects_and_units() {
        assert_eq!(guidance().len(), all().len());
        for s in all() {
            assert!(!s.help.description.is_empty(), "{}", s.key);
            assert!(s.matches_search(&s.key.to_ascii_lowercase()));
            assert!(!s.input_label().is_empty());
            if let Some(link) = s.help.reference {
                assert!(link.starts_with("https://") && !link.contains(char::is_whitespace), "{}", s.key);
            }
        }
        let find = |key| all().iter().find(|s| s.key == key).unwrap();
        assert!(find("HarvestAmountMultiplier").matches_search("wood from trees"));
        assert!(find("FastDecayInterval").matches_search("12 hours"));
        assert!(find("MaxActiveDTGoldIslands").matches_search("dragontopia limit game.ini"));
        assert!(!find("MaxActiveDTGoldIslands").matches_search("dragontopia gameusersettings.ini"));
        assert_eq!(find("AdminListURL").default_label(), "Game default: empty");
        assert_eq!(find("XPMultiplier").default_label(), "Game default: 1");
        assert_eq!(find("AllowCaveBuildingPvP").default_label(), "Game default: on");
        assert_eq!(find("DifficultyOffset").default_label(), "Game default unknown");
        assert_eq!(find("MaxActiveDTGoldIslands").default_label(), "Game default unknown");
        assert!(find("MaxActiveDTGoldIslands").input_label().contains("2,147,483,647"));
        assert!(find("CryoHospitalHoursToRegenHP").matches_search("lost colony health"));
        assert!(find("AllowTeslaCoilCaveBuildingPVP").matches_search("aberration tesla"));
        assert!(find("MaxTrainCars").matches_search("scorched earth train"));
        assert!(find("MaxTrainCars").matches_search("bob's tall tales"));
        assert!(find("BaseHexagonRewardMultiplier").matches_search("club ark tokens"));
        assert!(find("AnchoredVesselCheckRadius").matches_search("tides fortune radius"));
        assert!(!suits(find("AllowTeslaCoilCaveBuildingPVP"), Play::Pve));
        assert!(suits(find("AllowTeslaCoilCaveBuildingPVP"), Play::Pvp));
    }

    #[test]
    fn catalogue_has_unique_keys_and_typed_defaults() {
        let mut keys = std::collections::HashSet::new();
        assert_eq!(all().len(), 220);
        for row in all() {
            assert!(!row.title.is_empty() && !row.key.is_empty());
            assert!(keys.insert(row.key.to_ascii_lowercase()), "duplicate {}", row.key);
            let valid = match row.kind {
                _ if row.unknown_default() => true,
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
        assert_eq!(label("noTributeDownloads"), "No Tribute Downloads");
        assert_eq!(label("secret-name"), "secret-name");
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
        for key in ["bDisableFriendlyFire", "EnablePvPGamma", "PvPStructureDecay"] {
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
    fn pvp_decay_uses_the_keys_the_game_reads() {
        for key in ["PvPDinoDecay", "PvPStructureDecay"] {
            let setting = find("GameUserSettings.ini", "ServerSettings", key).expect(key);
            assert!(setting.kind == Kind::Bool && setting.default == "False", "{key}");
            assert!(suits(setting, Play::Pvp) && !suits(setting, Play::Pve), "{key}");
        }
        for key in ["DisableDinoDecayPvP", "DisableStructureDecayPvP", "AutoDestroyStructures"] {
            assert!(all().iter().all(|s| s.key != key), "the game reads no {key} line");
        }
        let found: Vec<_> = all()
            .iter()
            .filter(|s| s.matches_search("autodestroystructures"))
            .map(|s| s.key)
            .collect();
        assert_eq!(found, ["AutoDestroyOldStructuresMultiplier"], "its help says where the switch is");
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
            ("MaxActiveOutposts", USER),
            ("MaxActiveCityOutposts", USER),
            ("MaxActiveResourceCaches", USER),
            ("LimitBunkersPerTribeNum", USER),
            ("YoungIceFoxDeathCooldown", USER),
            ("WorldBossKingKaijuSpawnTime", USER),
            ("ForceGachaUnhappyInCaves", USER),
            ("NumGachasPerTribeForPenalty", GAME),
            ("GachasOverTribeLimitPenalty", GAME),
            ("AllowTeslaCoilCaveBuildingPVP", USER),
            ("CosmoWeaponAmmoReloadAmount", USER),
            ("MaxTrainCars", USER),
            ("ValgueroMemorialEntries", GAME),
            ("UseAstraeosTraversalBuff", USER),
            ("MaxAnchoredVesselsInRange", USER),
            ("NeedsPowerToActivateAquaticCompartments", USER),
            ("HexagonCostMultiplier", GAME),
            ("BaseHexagonRewardMultiplier", GAME),
            ("LimitReplicatorsPerSaddle", GAME),
            ("LimitCloningChambersInRangeNum", GAME),
            ("TribeTowerBonusMultiplier", GAME),
            ("AllowThirdPersonPlayer", USER),
            ("PreventOfflinePvP", USER),
            ("PreventOfflinePvPInterval", USER),
            ("MaxTributeDinos", USER),
            ("MaxTributeItems", USER),
            ("LimitGeneratorsNum", GAME),
            ("LimitGeneratorsRange", GAME),
            ("bDisableWirelessCrafting", GAME),
            ("WirelessCraftingRangeOverride", GAME),
            // Seen in the DevKit only: https://hypernatrema.com/ark/browse/settings
            ("RecallBeaconCountdownMultiplier", GAME),
            ("RecallBeaconCreaturesPerPlayer", GAME),
        ] {
            let found: Vec<_> = all().iter().filter(|s| s.key == key).map(|s| (s.file, s.section)).collect();
            assert_eq!(found, [place], "{key}");
        }
    }

    /// The lines ASA 104.11 added by itself to a GameUserSettings.ini without them, on The Island on 23 Dec 2026.
    #[test]
    fn defaults_match_what_a_server_wrote() {
        for (key, wrote) in [
            ("AllowThirdPersonPlayer", "True"),
            ("NeedsPowerToActivateAquaticCompartments", "True"),
            ("PlatformSaddleBuildAreaBoundsMultiplier", "1"),
            ("AlwaysAllowStructurePickup", "True"),
            ("StructurePickupHoldDuration", "0.5"),
            ("AllowHideDamageSourceFromLogs", "True"),
            ("RaidDinoCharacterFoodDrainMultiplier", "1"),
            ("PvEDinoDecayPeriodMultiplier", "1"),
            ("PerPlatformMaxStructuresMultiplier", "1"),
            ("MaxTamedDinos", "5000"),
            ("OverrideSecondsUntilBuriedTreasureAutoReveals", "1209600"),
            ("ItemStackSizeMultiplier", "1"),
            ("KickIdlePlayersPeriod", "3600"),
            ("bChatShowSteamName", "True"),
            ("ForceGachaUnhappyInCaves", "True"),
            ("LimitBunkersPerTribe", "True"),
            ("LimitBunkersPerTribeNum", "3"),
            ("AllowRidingDinosInsideBunkers", "True"),
            ("AllowDinoAIInsideBunkers", "True"),
            ("MinDistanceBetweenBunkers", "3000"),
            ("EnemyAccessBunkerHPThreshold", "0.25"),
            ("BunkerUnderHPThresholdDmgMultiplier", "0.0500000007"),
            ("CryoHospitalHoursToRegenHP", "1"),
            ("CryoHospitalHoursToRegenFood", "24"),
            ("CryoHospitalHoursToDrainTorpor", "1"),
            ("CryoHospitalMatingCooldownReduction", "2"),
            ("BloodforgeReinforceExtraDurability", "0.300000012"),
            ("BloodforgeReinforceResourceCostMultiplier", "3"),
            ("BloodforgeReinforceSpeedMultiplier", "0.100000001"),
            ("OutpostSigilRewardMultiplier", "1"),
            ("ElementalIslandShutdownFrequencyMultiplier", "1.66666663"),
            ("ElementalIslandShutdownDurationMultiplier", "1"),
        ] {
            let row = all().iter().find(|s| s.key == key).unwrap();
            let same = match (row.default.parse(), wrote.parse()) {
                (Ok(ours), Ok(wrote)) => row.same_number(ours, wrote),
                _ => row.default.eq_ignore_ascii_case(wrote),
            };
            assert!(same, "{key}: {} here, {wrote} written", row.default);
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
