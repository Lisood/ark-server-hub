//! Read-only breeding API and calculation model shared with both desktop editors.
use crate::{config::Server, dynamic, ini, launch, settings_file};
use chrono::{DateTime, Local};
use serde_json::{json, Value};

pub(crate) const KEYS: [&str; 4] = [
    "EggHatchSpeedMultiplier",
    "BabyMatureSpeedMultiplier",
    "BabyCuddleIntervalMultiplier",
    "BabyImprintAmountMultiplier",
];
const CARE_SECONDS: f64 = 8.0 * 3600.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Seconds(pub(crate) f64);

pub(crate) const REFERENCE_VERSION: u32 = 2;
pub(crate) const REFERENCE_CHECKED: &str = "2026-12-19";
pub(crate) const REFERENCE_SOURCE: &str =
    "ark.wiki.gg Reproduction tables (checked 2026-12-19), cross-checked with Beacon ArkSA creature classes";
pub(crate) const REFERENCE_LIMITATIONS: [&str; 4] = [
    "Standard variants only; Aberrant, X, R and modded variants may differ.",
    "No ASA build has live-observed breeding timings recorded yet; outcomes remain estimates.",
    "Assumes constant rates and immediate care; mid-cycle event changes are shown as separate schedules.",
    "Single-player tuning, GameUserSettings.ini rate overrides and sub-0.0001 clamped rates are unsupported.",
];

pub(crate) struct Species {
    pub(crate) name: &'static str,
    pub(crate) class: &'static str,
    pub(crate) variant: &'static str,
    pub(crate) source: &'static str,
    pub(crate) verified_build: Option<&'static str>,
    pub(crate) observed_birth: Option<Seconds>,
    pub(crate) observed_mature: Option<Seconds>,
    pub(crate) gestates: bool,
    pub(crate) birth: Seconds,
    pub(crate) mature: Seconds,
}

// Dataset v2 • standard variants only • no ASA build qualified yet.
// Independently converted factual durations to seconds from the Reproduction tables
// at https://ark.wiki.gg/wiki/{name} (checked 2026-12-19). No wiki text or art bundled.
// Cross-checked rounded durations and classes at https://usebeacon.app/Games/ArkSA/Mods/2399830/{class}.
// Assumptions: https://ark.wiki.gg/wiki/Imprinting and
// https://help.usebeacon.app/configs/arksa/breeding_multipliers/
// Gestation scaling: https://arktoolbox.net/guides/ark-breeding-multipliers
// Stable mask order. Keep the original four as the default comparison.
pub(crate) const DEFAULT_SELECTION: u8 = 15;
pub(crate) const SPECIES: [Species; 8] = [
    Species {
        name: "Rex",
        class: "Rex_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: false,
        birth: Seconds(17_998.561),
        mature: Seconds(333_333.313),
    },
    Species {
        name: "Giganotosaurus",
        class: "Gigant_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: false,
        birth: Seconds(179_985.609),
        mature: Seconds(878_348.704),
    },
    Species {
        name: "Argentavis",
        class: "Argent_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: false,
        birth: Seconds(10_587.389),
        mature: Seconds(196_078.422),
    },
    Species {
        name: "Direwolf",
        class: "Direwolf_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: true,
        birth: Seconds(15_037.593),
        mature: Seconds(175_438.594),
    },
    Species {
        name: "Dodo",
        class: "Dodo_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: false,
        birth: Seconds(2_999.760),
        mature: Seconds(55_555.555),
    },
    Species {
        name: "Raptor",
        class: "Raptor_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: false,
        birth: Seconds(7_199.424),
        mature: Seconds(133_333.328),
    },
    Species {
        name: "Spino",
        class: "Spino_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: false,
        birth: Seconds(13_845.047),
        mature: Seconds(256_410.250),
    },
    Species {
        name: "Thylacoleo",
        class: "Thylacoleo_Character_BP_C",
        variant: "Standard",
        source: REFERENCE_SOURCE,
        verified_build: None,
        observed_birth: None,
        observed_mature: None,
        gestates: true,
        birth: Seconds(15_037.593),
        mature: Seconds(175_438.594),
    },
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rates(pub(crate) [f64; 4]);

impl Rates {
    pub(crate) fn parse(values: &[String; 4]) -> Result<Self, String> {
        let mut rates = [0.0; 4];
        for (i, value) in values.iter().enumerate() {
            let number = value.trim().parse::<f64>().unwrap_or(f64::NAN);
            // Keep the preview within representable durations and interaction counts.
            if !((0.000001..=1_000_000.0).contains(&number) || i == 3 && number == 0.0) {
                return Err(format!(
                    "{} needs 0.000001–1000000{}.",
                    KEYS[i],
                    if i == 3 { " or zero" } else { "" }
                ));
            }
            rates[i] = number;
        }
        Ok(Self(rates))
    }

    pub(crate) fn values(self) -> [String; 4] {
        self.0.map(|value| value.to_string())
    }

    pub(crate) fn review_warning(self) -> Option<&'static str> {
        // A conservative review threshold, not a claim about ASA's exact clamping behavior.
        self.0[1..]
            .iter()
            .any(|v| *v < 0.0001)
            .then_some("Preview only. Growth, interval or imprint amount below 0.0001 may be clamped by the game.")
    }

    pub(crate) fn changes_from(self, baseline: Rates) -> impl Iterator<Item = usize> {
        (0..KEYS.len()).filter(move |&i| self.0[i] != baseline.0[i])
    }

    pub(crate) fn forecast(self, species: &Species) -> Forecast {
        let [hatch, growth, interval, amount] = self.0;
        let mature = species.mature.0 / growth;
        let care = CARE_SECONDS * interval;
        // Scheduled instants are n * care, n >= 1. Count them analytically so very
        // small intervals cannot lock the window. Exclude a tie with adulthood.
        let slots = (mature / care).floor();
        let available = if slots * care >= mature { (slots - 1.0).max(0.0) } else { slots };
        let nearest = (mature / care).round().max(1.0) * care;
        Forecast {
            birth: Seconds(species.birth.0 / hatch),
            mature: Seconds(mature),
            first: Seconds(care),
            available: available as u64,
            percent: (100.0 * amount * (available / slots.max(1.0))).min(100.0),
            near_boundary: (nearest - mature).abs() <= 1.0,
            margin: Seconds(mature - available * care),
        }
    }

    pub(crate) fn imprint_label(self, forecast: &Forecast) -> String {
        if self.review_warning().is_some() {
            "Unverified estimate".into()
        } else {
            forecast.imprint_label()
        }
    }

    pub(crate) fn suggested(mut self, shortest: &Species) -> Self {
        // Allow at least 5% of the shortest growth period to deliver first care.
        // Never lengthen an already shorter interval. Leave imprint amount alone.
        let target = shortest.mature.0 / self.0[1] * 0.95 / CARE_SECONDS;
        self.0[2] = self.0[2].min(((target * 1e6).floor() / 1e6).max(0.000001));
        self
    }
}

pub(crate) struct Forecast {
    pub(crate) birth: Seconds,
    pub(crate) mature: Seconds,
    pub(crate) first: Seconds,
    pub(crate) available: u64,
    pub(crate) percent: f64,
    pub(crate) near_boundary: bool,
    pub(crate) margin: Seconds,
}

impl Forecast {
    pub(crate) fn imprint_label(&self) -> String {
        if self.near_boundary {
            return "Uncertain (boundary)".into();
        }
        match self.percent {
            p if (99.95..100.0).contains(&p) => "<100%".into(),
            p if p > 0.0 && p < 0.05 => "<0.1%".into(),
            p => format!("≈{p:.1}%"),
        }
    }
}

pub(crate) fn has_queued_ini(server: &Server) -> bool {
    !server.pending_files.is_empty()
        || !server.pending_ini.is_empty()
        || !server.ini_guards.is_empty()
        || !server.foreign_pending.is_empty()
}

pub(crate) fn from_ini(game: &str, user: &str) -> Result<Rates, String> {
    const SECTION: &str = "/script/shootergame.shootergamemode";
    for (text, section, file) in [(game, SECTION, "Game.ini"), (user, "ServerSettings", "GameUserSettings.ini")] {
        if ini::count_key(text, section, "bUseSingleplayerSettings") > 1 {
            return Err(format!("Check repeated bUseSingleplayerSettings entries in {file}."));
        }
        if ini::get(text, section, "bUseSingleplayerSettings").is_some_and(|v| !(v.eq_ignore_ascii_case("false") || v == "0")) {
            return Err("Single-player tuning changes breeding rates and is unsupported.".into());
        }
    }
    let mut values = KEYS.map(|_| String::new());
    for (i, key) in KEYS.iter().enumerate() {
        // The live baseline reads ServerSettings first. Changing Game.ini alone
        // would leave that override in place, so disallow ambiguous suggestions.
        if ini::get(user, "ServerSettings", key).is_some() {
            return Err(format!(
                "Check {key} in GameUserSettings.ini. This calculator expects breeding rates in Game.ini."
            ));
        }
        if ini::count_key(game, SECTION, key) > 1 {
            return Err(format!("Check repeated {key} entries in Game.ini before using breeding estimates."));
        }
        let default = dynamic::rates()
            .find(|(name, _)| name == key)
            .ok_or_else(|| format!("Unknown rate {key}"))?
            .1;
        values[i] = ini::get(game, SECTION, key).unwrap_or_else(|| default.to_string());
    }
    Rates::parse(&values)
}

pub(crate) fn event_rates(server: &Server, normal: Rates, at: DateTime<Local>) -> Result<Rates, String> {
    let text = dynamic::render_with(server, at, &|key| {
        KEYS.iter().position(|k| k.eq_ignore_ascii_case(key)).map(|i| normal.0[i])
    });
    Rates::parse(&KEYS.map(|key| dynamic::setting_value(&text, key).unwrap_or_default()))
}

const TRIAL_KEYS: [&str; 4] = ["hatch", "growth", "interval", "amount"];

/// Parse the small, numeric allowlist before doing any disk I/O. Omitted rates
/// inherit the saved value, never another request's experiment.
fn options(query: &str) -> Result<(u8, [Option<String>; 4]), String> {
    if query.len() > 256 {
        return Err("The breeding query is too long.".into());
    }
    let mut species = None;
    let mut values: [Option<String>; 4] = Default::default();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or("Expected a breeding option and value.")?;
        let value = super::decoded(value);
        if key == "species" && species.is_none() {
            species = Some(
                value
                    .parse::<u8>()
                    .ok()
                    .filter(|v| *v != 0)
                    .ok_or("Select one or more supported creatures.")?,
            );
        } else if let Some(i) = TRIAL_KEYS.iter().position(|name| *name == key) {
            if values[i].replace(value).is_some() {
                return Err("Each breeding rate may be specified once.".into());
            }
        } else {
            return Err("Unexpected or repeated breeding option.".into());
        }
    }
    Rates::parse(&std::array::from_fn(|i| values[i].clone().unwrap_or_else(|| "1".into())))?;
    Ok((species.unwrap_or(DEFAULT_SELECTION), values))
}

fn scenario(kind: &str, rates: Result<Rates, String>, selected: &[&Species]) -> Value {
    let Ok(rates) = rates else {
        return json!({"kind":kind, "unavailable":true});
    };
    let warning = rates.review_warning();
    let rows: Vec<_> = selected
        .iter()
        .map(|species| {
            let f = rates.forecast(species);
            json!({
                "name":species.name, "variant":species.variant, "gestates":species.gestates,
                "birthSeconds":f.birth.0, "growthSeconds":f.mature.0, "firstCareSeconds":f.first.0,
                "interactions":f.available,
                "imprintPercent":(!f.near_boundary && warning.is_none()).then_some(f.percent),
                "imprintLabel":rates.imprint_label(&f),
                "nearBoundary":f.near_boundary, "lastCareMarginSeconds":(f.available > 0).then_some(f.margin.0)
            })
        })
        .collect();
    json!({"kind":kind, "rates":rates.0, "rows":rows, "warning":warning})
}

fn response(
    server: &Server,
    normal: Rates,
    next: Result<Rates, String>,
    selection: u8,
    trial: [Option<String>; 4],
    at: DateTime<Local>,
) -> Result<Value, String> {
    let selected: Vec<_> = SPECIES
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (selection & (1 << i) != 0).then_some(s))
        .collect();
    let shortest = selected
        .iter()
        .copied()
        .min_by(|a, b| a.mature.0.total_cmp(&b.mature.0))
        .ok_or("Select a creature.")?;
    let mut values = normal.values();
    for (field, value) in values.iter_mut().zip(trial) {
        if let Some(value) = value {
            *field = value;
        }
    }
    let rates = Rates::parse(&values)?;
    let baseline = next.as_ref().ok().copied();
    let queued = has_queued_ini(server);
    let mut scenarios = vec![scenario("saved", Ok(normal), &selected), scenario("next", next, &selected)];
    let transition = server.dynamic_enabled.then(|| dynamic::next_change(server, at)).flatten();
    if server.dynamic_enabled {
        scenarios.push(scenario("live", event_rates(server, normal, at), &selected));
        if let Some(change) = transition {
            scenarios.push(scenario("after", event_rates(server, normal, change), &selected));
        }
    }
    for (kind, proposal) in [("trial", rates), ("suggested", rates.suggested(shortest))] {
        let mut row = scenario(kind, Ok(proposal), &selected);
        // Revalidation must also notice a new queue whose rates still match.
        if !queued && baseline == Some(normal) && proposal.review_warning().is_none() {
            row["changedRates"] = json!(proposal.changes_from(normal).collect::<Vec<_>>());
        }
        scenarios.push(row);
    }
    // Do not serialize the server, INI text, event names or raw read errors.
    Ok(json!({
        "id":server.endpoint, "snapshot":at.to_rfc3339(), "transition":transition.map(|t| t.to_rfc3339()),
        "species":SPECIES.iter().map(|s| json!({
            "name":s.name, "class":s.class, "variant":s.variant, "source":s.source,
            "verifiedBuild":s.verified_build,
            "observedBirthSeconds":s.observed_birth.map(|v| v.0),
            "observedMatureSeconds":s.observed_mature.map(|v| v.0),
        })).collect::<Vec<_>>(),
        "selection":selection,"limiting":shortest.name, "keys":KEYS,"scenarios":scenarios, "queued":queued,
        "referenceVersion":REFERENCE_VERSION, "referenceChecked":REFERENCE_CHECKED,
        "referenceSource":REFERENCE_SOURCE, "verifiedGameBuild":null,
        "estimateOnly":true, "limitations":REFERENCE_LIMITATIONS
    }))
}

pub(super) fn preview(server: &Server, query: &str) -> Result<Value, String> {
    let (selection, trial) = options(query)?;
    if server.folder.trim().is_empty() {
        return Err("Select a server installation before previewing breeding rates.".into());
    }
    let files = settings_file::read_files(server);
    let [(_, game), (_, user)] = files.texts.as_slice() else {
        return Err("Both breeding settings files are required.".into());
    };
    if files.error.is_some() {
        return Err("Could not read the server's breeding settings.".into());
    }
    let normal = from_ini(game, user)?;
    let next = if !has_queued_ini(server) {
        Ok(normal)
    } else if server.pending_files.is_empty() && server.pending_ini.is_empty() {
        Err("Queued settings are unavailable.".into())
    } else {
        // Only the two relevant sections matter. Do not materialize startup
        // credentials, addresses or generated server ports for a web preview.
        match settings_file::FILES.map(|name| launch::text_with_waiting(server, name)) {
            [Ok(game), Ok(user)] => from_ini(&game, &user),
            _ => Err("Queued settings are unavailable.".into()),
        }
    };
    response(server, normal, next, selection, trial, Local::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_a_trial_leaves_saved_and_queued_rates_intact() {
        let root = crate::paths::own_dir("web-breeding");
        let section = "/script/shootergame.shootergamemode";
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "profile".into(),
            pending_ini: vec![["Game.ini".into(), section.into(), KEYS[1].into(), "6".into()]],
            ..Server::default()
        };
        let dir = server.ini_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let game = format!("[{section}]\nBabyMatureSpeedMultiplier=3\nUnrelated=private-text\n");
        std::fs::write(dir.join("Game.ini"), &game).unwrap();
        let data = preview(&server, "growth=12&species=1").unwrap();
        let scenarios = &data["scenarios"];
        assert_eq!(scenarios[0]["rates"][1], 3.0);
        assert_eq!(scenarios[1]["rates"][1], 6.0);
        assert_eq!(scenarios[2]["rates"][1], 12.0);
        assert!(scenarios[2]["changedRates"].is_null());
        assert!(scenarios[3]["changedRates"].is_null());
        assert!(!data.to_string().contains("private-text"));
        assert_eq!(std::fs::read_to_string(dir.join("Game.ini")).unwrap(), game);
        assert!(!dir.join("GameUserSettings.ini").exists());
        assert_eq!(server.pending_ini[0][3], "6");
        let mut matching = server;
        matching.pending_ini[0][3] = "3".into();
        let matching = preview(&matching, "growth=12&species=1").unwrap();
        assert_eq!(matching["queued"], true);
        assert_eq!(matching["scenarios"][0]["rates"], matching["scenarios"][1]["rates"]);
        assert!(matching["scenarios"][2]["changedRates"].is_null());
    }

    #[test]
    fn the_api_exposes_only_breeding_data_and_reuses_the_desktop_math() {
        let server = Server {
            endpoint: "server-43".into(),
            folder: "never-return-this-path".into(),
            dynamic_enabled: true,
            dynamic_base: "BabyMatureSpeedMultiplier=x2\nPrivate=never-return-this-text".into(),
            ..Server::default()
        };
        let (selection, trial) = options("growth=50&amount=0.5&species=9").unwrap();
        let result = response(
            &server,
            Rates([1.0, 3.0, 1.0, 1.0]),
            Err("never-return-this-error".into()),
            selection,
            trial,
            Local::now(),
        )
        .unwrap();
        assert!(!result.to_string().contains("never-return"));
        assert_eq!(result["id"], "server-43");
        assert_eq!(result["limiting"], "Direwolf");
        let rows = &result["scenarios"];
        assert_eq!(rows[1]["unavailable"], true);
        assert_eq!(rows[2]["rates"][1], 6.0);
        assert_eq!(rows[3]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(rows[3]["rows"][1]["interactions"], 0);
        assert_eq!(rows[4]["rows"][1]["imprintPercent"], 50.0);
    }

    #[test]
    fn invalid_or_duplicate_trial_parameters_fail_before_any_read() {
        for query in [
            "species=0",
            "species=256",
            "species=1&species=2",
            "interval=NaN",
            "growth=1&growth=2",
            "hatch=0",
            "amount=-1",
            "folder=test",
            "amount=",
        ] {
            assert!(options(query).is_err(), "{query}");
        }
        assert_eq!(options("").unwrap(), (15, Default::default()));
        assert!(options("amount=0&interval=0.2").is_ok());
    }

    #[test]
    fn relative_factors_use_saved_rates_once_and_shorten_intervals() {
        let normal = from_ini(
            "[/Script/ShooterGame.ShooterGameMode]\nBabyMatureSpeedMultiplier=3\nBabyCuddleIntervalMultiplier=0.4",
            "",
        )
        .unwrap();
        let server = Server {
            dynamic_base: "BabyMatureSpeedMultiplier=x2\nBabyCuddleIntervalMultiplier=x4\nEggHatchSpeedMultiplier=2".into(),
            ..Server::default()
        };
        let event = event_rates(&server, normal, Local::now()).unwrap();
        assert_eq!(event, Rates([2.0, 6.0, 0.1, 1.0]));
        let gestation = event.forecast(&SPECIES[3]);
        assert_eq!(gestation.birth, Seconds(15_037.593 / 2.0));
        assert_eq!(gestation.mature, Seconds(175_438.594 / 6.0));
        assert_eq!(gestation.first, Seconds(2880.0));
    }

    #[test]
    fn exact_maturity_is_excluded_even_if_display_rounding_hides_the_difference() {
        let mut species = Species {
            name: "Fixture",
            class: "Fixture",
            variant: "Standard",
            source: REFERENCE_SOURCE,
            verified_build: None,
            observed_birth: None,
            observed_mature: None,
            gestates: false,
            birth: Seconds(1.0),
            mature: Seconds(2.0 * CARE_SECONDS),
        };
        let normal = Rates([1.0; 4]);
        let tied = normal.forecast(&species);
        assert!(tied.near_boundary);
        assert_eq!(tied.imprint_label(), "Uncertain (boundary)");
        assert_eq!(tied.margin, Seconds(CARE_SECONDS));
        assert_eq!((tied.available, tied.percent), (1, 50.0));
        species.mature.0 += 0.001;
        let later = normal.forecast(&species);
        assert!(later.near_boundary && later.margin.0 < 0.002);
        assert_eq!(later.imprint_label(), "Uncertain (boundary)");
        assert_eq!(later.mature.0.round(), tied.mature.0.round());
        assert_eq!((later.available, later.percent), (2, 100.0));
        let partial = Rates([1.0, 1.0, 1.0, 0.25]).forecast(&species);
        assert_eq!((partial.available, partial.percent), (2, 25.0));
        species.mature.0 += 2.0;
        let close = Rates([1.0, 1.0, 1.0, 0.99999]).forecast(&species);
        assert_eq!(close.imprint_label(), "<100%");
        assert!(!close.near_boundary);
    }

    #[test]
    fn reviewed_edits_are_distinct_and_omit_unchanged_rates() {
        let normal = Rates([1.0; 4]);
        let compare = |query| {
            let (selection, trial) = options(query).unwrap();
            response(&Server::default(), normal, Ok(normal), selection, trial, Local::now()).unwrap()
        };
        let data = compare("species=255&growth=50");
        assert_eq!(data["limiting"], "Dodo");
        assert_eq!(data["scenarios"][2]["rows"].as_array().unwrap().len(), 8);
        assert_eq!(data["scenarios"][2]["changedRates"], json!([1]));
        assert_eq!(data["scenarios"][3]["changedRates"], json!([1, 2]));
        let tiny = compare("species=16&growth=1000000");
        assert!(tiny["scenarios"][3]["warning"].is_string());
        assert!(tiny["scenarios"][3]["changedRates"].is_null());
        assert_eq!(compare("")["scenarios"][2]["changedRates"], json!([]));
    }

    #[test]
    fn suggestion_fits_shortest_without_changing_imprint_amount() {
        let trial = Rates([1.0, 50.0, 1.0, 0.5]);
        assert_eq!(trial.forecast(&SPECIES[3]).available, 0);
        let shortest = SPECIES.iter().min_by(|a, b| a.mature.0.total_cmp(&b.mature.0)).unwrap();
        let proposal = trial.suggested(shortest);
        for species in &SPECIES {
            let forecast = proposal.forecast(species);
            assert!(forecast.first.0 <= forecast.mature.0 * 0.95);
            assert!(forecast.available > 0);
            assert!((forecast.percent - 50.0).abs() < 1e-8);
        }
        assert_eq!(proposal.suggested(&SPECIES[0]), proposal);
    }

    #[test]
    fn invalid_and_unsupported_values_are_not_silent_defaults() {
        for value in ["", "NaN", "inf", "-1", "0", "1e-200", "x2"] {
            let mut trial = Rates([1.0; 4]).values();
            trial[2] = value.into();
            assert!(Rates::parse(&trial).is_err());
        }
        assert!(from_ini("[/Script/ShooterGame.ShooterGameMode]\nbUseSingleplayerSettings=True", "").is_err());
        assert!(from_ini("", "[ServerSettings]\nbUseSingleplayerSettings=True").is_err());
        assert!(from_ini("", "[ServerSettings]\nbUseSingleplayerSettings=1").is_err());
        assert!(from_ini(
            "[/Script/ShooterGame.ShooterGameMode]\nbUseSingleplayerSettings=False\nbUseSingleplayerSettings=False",
            ""
        )
        .is_err());
        assert!(from_ini(
            "[/Script/ShooterGame.ShooterGameMode]\nBabyMatureSpeedMultiplier=2\nBabyMatureSpeedMultiplier=4",
            ""
        )
        .is_err());
        assert!(from_ini("", "[ServerSettings]\nBabyCuddleIntervalMultiplier=1").is_err());
        assert_eq!(
            from_ini("", "[ServerSettings]\nbUseSingleplayerSettings=False").unwrap(),
            Rates([1.0; 4])
        );
        assert_eq!(Rates([1.0, 1.0, 1.0, 0.0]).forecast(&SPECIES[0]).percent, 0.0);
    }

    #[test]
    fn dataset_provenance_and_limitations_stay_honest_without_invented_timings() {
        let names: Vec<&str> = SPECIES.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "Rex",
                "Giganotosaurus",
                "Argentavis",
                "Direwolf",
                "Dodo",
                "Raptor",
                "Spino",
                "Thylacoleo",
            ]
        );
        for species in &SPECIES {
            assert_eq!(species.variant, "Standard");
            assert!(!species.source.is_empty());
            assert_eq!(species.verified_build, None);
            assert_eq!(species.observed_birth, None);
            assert_eq!(species.observed_mature, None);
        }
        let data = response(
            &Server::default(),
            Rates([1.0; 4]),
            Ok(Rates([1.0; 4])),
            255,
            Default::default(),
            Local::now(),
        )
        .unwrap();
        assert_eq!(data["referenceVersion"], REFERENCE_VERSION);
        assert_eq!(data["referenceChecked"], REFERENCE_CHECKED);
        assert_eq!(data["referenceSource"], REFERENCE_SOURCE);
        assert!(data["verifiedGameBuild"].is_null());
        assert_eq!(data["estimateOnly"], true);
        assert_eq!(data["limitations"].as_array().unwrap().len(), REFERENCE_LIMITATIONS.len());
        for row in data["species"].as_array().unwrap() {
            assert_eq!(row["variant"], "Standard");
            assert!(row["verifiedBuild"].is_null());
            assert!(row["observedBirthSeconds"].is_null());
            assert!(row["observedMatureSeconds"].is_null());
        }
    }

    #[test]
    fn boundary_windows_clamped_rates_mid_cycle_events_and_guarded_queues_withhold_unsafe_claims() {
        // First care boundary: just below, exact tie, and just above 1 * CARE_SECONDS.
        let make = |mature| Species {
            name: "Boundary",
            class: "Boundary_BP_C",
            variant: "Standard",
            source: REFERENCE_SOURCE,
            verified_build: None,
            observed_birth: None,
            observed_mature: None,
            gestates: false,
            birth: Seconds(60.0),
            mature: Seconds(mature),
        };
        let unit = Rates([1.0; 4]);
        let before_first = unit.forecast(&make(CARE_SECONDS - 0.5));
        let exact_first = unit.forecast(&make(CARE_SECONDS));
        let after_first = unit.forecast(&make(CARE_SECONDS + 0.5));
        assert_eq!((before_first.available, before_first.near_boundary), (0, true));
        assert_eq!((exact_first.available, exact_first.near_boundary), (0, true));
        assert_eq!((after_first.available, after_first.near_boundary), (1, true));
        for forecast in [&before_first, &exact_first, &after_first] {
            assert_eq!(forecast.imprint_label(), "Uncertain (boundary)");
        }

        // Final care boundary just below 3 * CARE_SECONDS still flags near_boundary.
        let before_third = unit.forecast(&make(3.0 * CARE_SECONDS - 0.001));
        assert_eq!((before_third.available, before_third.near_boundary), (2, true));
        assert_eq!(before_third.imprint_label(), "Uncertain (boundary)");
        let tiny_imprint = Rates([1.0, 1.0, 1.0, 0.0002]).forecast(&make(2.5 * CARE_SECONDS));
        assert_eq!(tiny_imprint.imprint_label(), "<0.1%");

        // Clamped/extreme suggestion never drops to zero or produces NaN and withholds percentage.
        let tiny_species = make(10.0);
        let extreme = Rates([1.0, 1_000_000.0, 1.0, 1.0]).suggested(&tiny_species);
        assert!(extreme.0[2] >= 0.000001 && extreme.0[2].is_finite());
        assert!(extreme.review_warning().is_some());
        let extreme_forecast = extreme.forecast(&tiny_species);
        assert!(extreme_forecast.mature.0.is_finite() && extreme_forecast.margin.0.is_finite());
        assert_eq!(extreme.imprint_label(&extreme_forecast), "Unverified estimate");
        let api_clamped = scenario("suggested", Ok(extreme), &[&SPECIES[4]]);
        assert!(api_clamped["rows"][0]["imprintPercent"].is_null());
        assert_eq!(api_clamped["rows"][0]["imprintLabel"], "Unverified estimate");

        // Mid-cycle event transition produces separate live and after schedules.
        let now = chrono::TimeZone::with_ymd_and_hms(&Local, 2027, 1, 9, 12, 0, 0).earliest().unwrap();
        let mut server = Server {
            endpoint: "mid-cycle".into(),
            dynamic_enabled: true,
            dynamic_profiles: vec![crate::config::DynamicProfile {
                name: "Weekend".into(),
                days: crate::schedule::ALL_DAYS,
                from: "11:00".into(),
                to: "13:59".into(),
                ini: "BabyMatureSpeedMultiplier=x2\nBabyCuddleIntervalMultiplier=x2".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mid = response(
            &server,
            Rates([1.0, 2.0, 0.5, 1.0]),
            Ok(Rates([1.0, 2.0, 0.5, 1.0])),
            15,
            Default::default(),
            now,
        )
        .unwrap();
        assert!(mid["transition"].is_string());
        let live = mid["scenarios"].as_array().unwrap().iter().find(|s| s["kind"] == "live").unwrap();
        let after = mid["scenarios"].as_array().unwrap().iter().find(|s| s["kind"] == "after").unwrap();
        assert_eq!(live["rates"], json!([1.0, 4.0, 0.25, 1.0]));
        assert_eq!(after["rates"], json!([1.0, 2.0, 0.5, 1.0]));

        // Guarded queue (ini_guards) marks queued=true and withholds changedRates.
        server.ini_guards.insert("Game.ini".into(), "guard-token".into());
        let guarded = response(
            &server,
            Rates([1.0; 4]),
            Ok(Rates([1.0; 4])),
            1,
            [Some("4".into()), None, None, None],
            now,
        )
        .unwrap();
        assert_eq!(guarded["queued"], true);
        let trial = guarded["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["kind"] == "trial")
            .unwrap();
        assert!(trial["changedRates"].is_null());
    }
}
