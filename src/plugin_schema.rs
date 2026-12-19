//! Reviewed, partial contracts. PluginInfo identifies the format only. It never
//! grants trust to a package or permission to apply settings.
//!
//! Publisher references (reviewed December 2026)
//! https://forum.ark-server-api.com/resources/asa-arkshop.34/ (1.82)
//! https://forum.ark-server-api.com/resources/asa-permissions.33/ (1.1)
//! https://github.com/ArkServerApi/ASA-Plugins/tree/master/ArkShop/Configs (1.82)
//! https://github.com/ArkServerApi/ASA-Plugins/tree/master/Permissions/Configs (1.2)
//! https://github.com/ArkServerApi/ASA-Plugins/blob/master/ArkShop/ArkShop/Private/ArkShop.cpp#L512-L548
//! https://github.com/ArkServerApi/ASA-Plugins/blob/master/ArkShop/ArkShop/Private/ArkShop.cpp#L668-L679
//! https://github.com/ArkServerApi/ASA-Plugins/blob/master/ArkShop/ArkShop/Private/Store.cpp#L498-L550
//! https://github.com/ArkServerApi/ASA-Plugins/blob/master/ArkShop/ArkShop/Private/TimedRewards.cpp#L15-L20
//! https://github.com/ArkServerApi/ASA-Plugins/blob/master/Permissions/Permissions/Private/Main.cpp#L883-L903
//!
//! Don't infer defaults, required sections or allowed ranges from sample values.
//! Only the documented keys are checked. Preserve the source text verbatim.
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Schema {
    Shop182,
    Permissions11,
    Permissions12,
}

pub(crate) fn lookup(name: &str, full_name: &str, version: &str, file: &str) -> Option<Schema> {
    if !file.eq_ignore_ascii_case("config.json") {
        return None;
    }
    // Use exact metadata tokens. These versions aren't semver.
    match (name, full_name, version) {
        ("ArkShop", "Ark:SA ArkShop", "1.82") => Some(Schema::Shop182),
        ("Permissions", "Ark:SA Permissions", "1.1") => Some(Schema::Permissions11),
        ("Permissions", "Ark:SA Permissions", "1.2") => Some(Schema::Permissions12),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Object,
    Switch,
    Text,
    Number,
    Integer,
    PageSize,
    Port,
    SyncSeconds,
}

use Kind::*;

pub(crate) struct Rule {
    path: &'static str,
    kind: Kind,
    pub help: &'static str,
}

const fn rule(path: &'static str, kind: Kind, help: &'static str) -> Rule {
    Rule { path, kind, help }
}

impl Rule {
    fn accepts(&self, value: &Value) -> bool {
        match self.kind {
            Object => value.is_object(),
            Switch => value.is_boolean(),
            Text => value.is_string(),
            Number => value.as_f64().is_some_and(|v| (v as f32).is_finite()),
            Integer => value.as_i64().is_some_and(|n| i32::try_from(n).is_ok()),
            // Store.cpp divides by this value when showing shop pages.
            PageSize => value.as_i64().is_some_and(|n| (1..=i32::MAX as i64).contains(&n)),
            Port => value.as_u64().is_some_and(|n| (1..=65535).contains(&n)),
            SyncSeconds => value.as_i64().is_some_and(|n| (20..=i32::MAX as i64).contains(&n)),
        }
    }

    pub fn accepts_number(&self, token: &str) -> bool {
        serde_json::from_str::<Value>(token).is_ok_and(|value| self.accepts(&value))
    }

    pub fn expected(&self) -> &'static str {
        match self.kind {
            Object => "an object",
            Switch => "true or false",
            Text => "text in quotes",
            Number => "a finite 32-bit number",
            Integer => "a 32-bit whole number",
            PageSize => "a whole number from 1 to 2147483647",
            Port => "a port from 1 to 65535",
            SyncSeconds => "at least 20 seconds, as a whole number",
        }
    }
}

const STORAGE: &[Rule] = &[
    rule(
        "UseMysql",
        Switch,
        "Use MySQL or MariaDB when on, SQLite when off. Changing storage does not migrate data.",
    ),
    rule("MysqlHost", Text, "Database server address. Required for MySQL."),
    rule("MysqlUser", Text, "Database account. Required for MySQL."),
    rule("MysqlPass", Text, "Private password for the database account."),
    rule("MysqlDB", Text, "Database name. Required for MySQL."),
    rule("MysqlPort", Port, "MySQL connection port, from 1 to 65535."),
];

const DB_PATH: &str = "SQLite database path. Leave blank for the plugin default.";

const SHOP: &[Rule] = &[
    rule("Mysql", Object, "Database connection settings."),
    rule("Mysql.MysqlPlayersTable", Text, "Optional MySQL table name for players."),
    rule("Mysql.MysqlLogTable", Text, "Optional MySQL table name for transactions."),
    rule("General", Object, "Shop behaviour and rewards."),
    rule("General.Discord", Object, "Discord logging settings."),
    rule(
        "General.Discord.Enabled",
        Switch,
        "Send shop logs to Discord using the private webhook URL.",
    ),
    rule("General.Discord.SenderName", Text, "Sender shown on Discord messages."),
    rule(
        "General.Discord.URL",
        Text,
        "Private Discord webhook. Required for Discord logging.",
    ),
    rule("General.TimedPointsReward", Object, "Rewards for time spent playing."),
    rule(
        "General.TimedPointsReward.Enabled",
        Switch,
        "Award points for play time using the configured permission groups.",
    ),
    rule(
        "General.TimedPointsReward.Interval",
        Integer,
        "Minutes between reward checks. Required when timed rewards are enabled.",
    ),
    rule(
        "General.TimedPointsReward.StackRewards",
        Switch,
        "Add all matching group rewards when on. When off, use only the highest reward.",
    ),
    rule(
        "General.TimedPointsReward.AlwaysSendNotifications",
        Switch,
        "Always notify players about timed rewards.",
    ),
    rule("General.TimedPointsReward.Groups", Object, "Reward amounts by permission group."),
    rule(
        "General.ItemsPerPage",
        PageSize,
        "Number of entries shown on each shop page. Use at least one.",
    ),
    rule("General.ShopDisplayTime", Number, "How long the shop stays on screen."),
    rule("General.ShopTextSize", Number, "Scale the text shown in the shop."),
    rule("General.DbPathOverride", Text, DB_PATH),
    rule("General.DefaultKit", Text, "Name of the default kit from Kits."),
    rule("General.GiveDinosInCryopods", Switch, "Deliver purchased creatures in cryopods."),
    rule("General.CryoLimitedTime", Switch, "Limit the lifetime of shop cryopods."),
    rule(
        "General.UseOriginalTradeCommandWithUI",
        Switch,
        "Keep the original trade command when using the shop UI.",
    ),
    rule("General.PreventUseNoglin", Switch, "Restrict shop access during Noglin control."),
    rule(
        "General.PreventUseUnconscious",
        Switch,
        "Prevent unconscious players from using the shop.",
    ),
    rule(
        "General.PreventUseHandcuffed",
        Switch,
        "Prevent handcuffed players from using the shop.",
    ),
    rule(
        "General.PreventUseCarried",
        Switch,
        "Prevent players from using the shop while being carried.",
    ),
];

const REWARD: Rule = rule(
    "Amount",
    Integer,
    "Points awarded to members of this permission group at each interval.",
);

const PERMISSIONS: &[Rule] = &[
    rule("DbPathOverride", Text, DB_PATH),
    rule("MysqlPlayersTable", Text, "Optional MySQL table name for players."),
    rule("MysqlGroupsTable", Text, "Optional MySQL table name for groups."),
    rule("MysqlTribesTable", Text, "Optional MySQL table name for tribes."),
    rule(
        "ClusterSyncTime",
        SyncSeconds,
        "Seconds between permissions refreshes across the cluster. Minimum 20 seconds.",
    ),
];

const NOTIFICATIONS: &[Rule] = &[
    rule(
        "HideAllPlayerSuccessMessages",
        Switch,
        "Hide successful operation messages from players.",
    ),
    rule("SendMessagesAsNotification", Switch, "Show messages as on-screen notifications."),
    rule("TextSize", Number, "Scale the notification text."),
    rule("DisplayTime", Number, "How long notifications remain visible."),
];

impl Schema {
    pub fn name(self) -> &'static str {
        match self {
            Self::Shop182 => "ArkShop 1.82",
            Self::Permissions11 => "Permissions 1.1",
            Self::Permissions12 => "Permissions 1.2",
        }
    }

    fn rules(self) -> &'static [Rule] {
        match self {
            Self::Shop182 => SHOP,
            Self::Permissions11 | Self::Permissions12 => PERMISSIONS,
        }
    }

    fn extra(self) -> &'static [Rule] {
        if self == Self::Permissions12 {
            NOTIFICATIONS
        } else {
            &[]
        }
    }

    pub fn field(self, path: &str) -> Option<&'static Rule> {
        if self == Self::Shop182 && path == "General.TimedPointsReward.Groups.*.Amount" {
            return Some(&REWARD);
        }
        let storage = if self == Self::Shop182 {
            path.strip_prefix("Mysql.")
        } else {
            Some(path)
        };
        self.rules()
            .iter()
            .chain(self.extra())
            .find(|rule| rule.path == path)
            .or_else(|| STORAGE.iter().find(|rule| Some(rule.path) == storage))
    }

    /// Called after the engine's bounded duplicate-key and syntax checks.
    /// Never include input strings, private values or dynamic keys in an error.
    pub fn validate(self, text: &str) -> Result<(), String> {
        let root: Value = serde_json::from_str(text).map_err(|_| "Check the JSON syntax.")?;
        if !root.is_object() {
            return Err(format!("{} needs a JSON object in config.json.", self.name()));
        }
        let check = |node: &Value, prefix: &str, rule: &Rule| {
            let value = rule.path.split('.').try_fold(node, |v, key| v.get(key));
            if value.is_some_and(|v| !rule.accepts(v)) {
                return Err(format!(
                    "{prefix}{} needs {}. Use Raw files to repair its type.",
                    rule.path,
                    rule.expected()
                ));
            }
            Ok(())
        };
        for rule in self.rules().iter().chain(self.extra()) {
            check(&root, "", rule)?;
        }
        let (storage, prefix) = if self == Self::Shop182 {
            let discord = &root["General"]["Discord"];
            if discord["Enabled"] == true && !filled(&discord["URL"]) {
                return Err("Set General.Discord.URL or turn off Discord logging.".into());
            }
            (&root["Mysql"], "Mysql.")
        } else {
            (&root, "")
        };
        for rule in STORAGE {
            check(storage, prefix, rule)?;
        }
        if storage["UseMysql"] == true {
            for key in ["MysqlHost", "MysqlUser", "MysqlDB"] {
                if !filled(&storage[key]) {
                    return Err(format!("Set {prefix}{key} or turn off MySQL."));
                }
            }
        }
        if self == Self::Shop182 {
            if storage.get("UseMysql").is_none() {
                return Err("Add Mysql.UseMysql. Choose false for SQLite or true for MySQL.".into());
            }
            let rewards = &root["General"]["TimedPointsReward"];
            if rewards.get("Enabled").is_none() {
                return Err("Add General.TimedPointsReward.Enabled. Set it to false to disable rewards.".into());
            }
            if rewards["Enabled"] == true && rewards.get("Interval").is_none() {
                return Err("Set General.TimedPointsReward.Interval in minutes or turn off timed rewards.".into());
            }
            if let Some(groups) = rewards["Groups"].as_object() {
                for group in groups.values() {
                    if !group.is_object() || group.get("Amount").is_some_and(|amount| !REWARD.accepts(amount)) {
                        return Err("Each timed reward group needs an object. Use a 32-bit whole number for Amount.".into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn filled(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_are_specific_to_file_identity_and_exact_version() {
        let full = "Ark:SA ArkShop";
        assert_eq!(lookup("ArkShop", full, "1.82", "Config.json"), Some(Schema::Shop182));
        assert!(lookup("ArkShop", full, "1.820", "config.json").is_none());
        assert!(lookup("Other", full, "1.82", "config.json").is_none());
        assert!(lookup("ArkShop", "Fork", "1.82", "config.json").is_none());
        assert!(lookup("ArkShop", full, "1.82", "other.json").is_none());
        assert!(lookup("ArkShop", full, "1.82", "nested/config.json").is_none());
        for (version, schema) in [("1.1", Schema::Permissions11), ("1.2", Schema::Permissions12)] {
            assert_eq!(lookup("Permissions", "Ark:SA Permissions", version, "config.json"), Some(schema));
        }
    }

    #[test]
    fn storage_checks_are_scoped_and_never_echo_private_data() {
        let shop = Schema::Shop182;
        shop.validate(r#"{"Mysql":{"UseMysql":false},"General":{"TimedPointsReward":{"Enabled":false}},"Other":{"MysqlPort":-1}}"#)
            .unwrap();
        shop.validate(r#"{"Mysql":{"UseMysql":true,"MysqlHost":"db","MysqlUser":"hub","MysqlDB":"shop","MysqlPort":3306},"General":{"TimedPointsReward":{"Enabled":false}}}"#)
            .unwrap();
        for invalid in [
            r#"{"Mysql":{"UseMysql":true,"MysqlPass":"private"}}"#,
            r#"{"Mysql":{"MysqlPass":{"private":1}}}"#,
            r#"{"General":{"Discord":{"Enabled":true,"SenderName":"private"}}}"#,
            r#"{"Mysql":{"MysqlPort":65536},"private":null}"#,
            r#"{"Mysql":{"MysqlPort":0},"private":null}"#,
        ] {
            assert!(!shop.validate(invalid).unwrap_err().contains("private"));
        }
    }

    #[test]
    fn required_shop_values_and_reward_limits_follow_the_loader() {
        let shop = Schema::Shop182;
        let mut config = serde_json::json!({
            "Mysql": {"UseMysql":false},
            "General":{"ItemsPerPage":1, "TimedPointsReward":{"Enabled":true, "Interval":5, "Groups":{"private-group":{"Amount":2}}}}
        });
        shop.validate(&config.to_string()).unwrap();
        config["General"]["ItemsPerPage"] = 0.into();
        assert!(shop.validate(&config.to_string()).unwrap_err().contains("ItemsPerPage"));
        config["General"]["ItemsPerPage"] = 10.into();
        let groups = "/General/TimedPointsReward/Groups/private-group/Amount";
        *config.pointer_mut(groups).unwrap() = i64::MAX.into();
        let error = shop.validate(&config.to_string()).unwrap_err();
        assert!(error.contains("Amount") && !error.contains("private-group"));
        *config.pointer_mut(groups).unwrap() = 123.into();
        config["General"]["TimedPointsReward"].as_object_mut().unwrap().remove("Interval");
        assert!(shop.validate(&config.to_string()).unwrap_err().contains("Interval"));
        config["General"]["TimedPointsReward"]["Enabled"] = false.into();
        shop.validate(&config.to_string()).unwrap();
        assert!(shop.validate(r#"{"Mysql":{"UseMysql":false}}"#).unwrap_err().contains("Enabled"));
        assert!(shop.validate("{}").unwrap_err().contains("UseMysql"));
    }

    #[test]
    fn reviewed_keys_have_consistent_types_without_restricting_unknown_extensions() {
        let permissions = Schema::Permissions11;
        assert!(permissions.validate("[]").is_err());
        assert!(permissions
            .validate(r#"{"ClusterSyncTime":19}"#)
            .unwrap_err()
            .contains("20 seconds"));
        permissions.validate(r#"{"ClusterSyncTime":20,"TextSize":"custom"}"#).unwrap();
        assert!(Schema::Permissions12.validate(r#"{"TextSize":"custom"}"#).is_err());
        let shop = Schema::Shop182;
        shop.validate(r#"{"Mysql":{"UseMysql":false},"General":{"TimedPointsReward":{"Enabled":false},"ItemsPerPage":5,"Extra":12345678901234567890},"ClusterSyncTime":1}"#)
            .unwrap();
        assert!(shop
            .validate(r#"{"General":{"ItemsPerPage":1.5}}"#)
            .unwrap_err()
            .contains("ItemsPerPage"));
        assert!(shop
            .validate(r#"{"General":{"TimedPointsReward":{"StackRewards":1}}}"#)
            .unwrap_err()
            .contains("StackRewards"));
        assert!(shop.validate(r#"{"General":[]}"#).unwrap_err().contains("General"));
        shop.validate(
            r#"{"Mysql":{"UseMysql":false},"General":{"TimedPointsReward":{"Enabled":false},"Discord":{"Enabled":false,"URL":""}}}"#,
        )
        .unwrap();
    }
}
