use super::*;
use serde_json::Value;
use std::io::{Seek, SeekFrom};

// Validation never serialises user JSON. Keep the actual top-level numeric tokens
// because the loader's decimal metadata does not obey semantic version rules.
fn json(text: &str) -> Result<(Value, BTreeMap<String, String>)> {
    let mut scopes: Vec<BTreeSet<String>> = Vec::new();
    let mut tokens = BTreeMap::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                if scopes.len() >= 64 {
                    return Err("JSON nesting exceeds 64 levels.".into());
                }
                scopes.push(BTreeSet::new());
            }
            b'}' | b']' => {
                scopes.pop();
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1
                    }
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err("Unterminated JSON string.".into());
                }
                let tail = text[i + 1..].trim_start();
                if let Some(value) = tail.strip_prefix(':') {
                    let key: String = serde_json::from_str(&text[start..=i]).map_err(|_| "Invalid JSON key.")?;
                    if let Some(keys) = scopes.last_mut() {
                        if !keys.insert(key.clone()) {
                            return Err(format!("Two settings in the same group are both called {key}. Keep only one."));
                        }
                    }
                    if scopes.len() == 1 && matches!(key.as_str(), "Version" | "MinApiVersion") {
                        tokens.insert(
                            key,
                            value.trim_start().split([',', '}']).next().unwrap_or_default().trim().to_owned(),
                        );
                    }
                }
            }
            _ => {}
        }
        i += 1
    }
    let v = serde_json::from_str(text).map_err(|e| format!("Invalid JSON at line {}, column {}.", e.line(), e.column()))?;
    Ok((v, tokens))
}
pub(super) fn check_config(file: &str, text: &str) -> Result<()> {
    if text.contains('\0') || text.len() as u64 > MAX_CONFIG {
        return Err("Settings must be text up to 4 MiB.".into());
    }
    if file.to_ascii_lowercase().ends_with(".json") {
        json(text)?;
    }
    Ok(())
}
pub(super) fn parse(bytes: &[u8], p: &mut Plugin) -> Result<()> {
    let text = crate::ini::decode_checked(bytes).map_err(err)?;
    let (v, tokens) = json(&text)?;
    if !v.is_object() {
        return Err("PluginInfo.json must contain a JSON object.".into());
    }
    for field in ["FullName", "Description"] {
        if v.get(field).is_some_and(|value| !value.is_string()) {
            return Err(format!("{field} must be text in PluginInfo.json."));
        }
    }
    p.prevent_unloading = v
        .get("PreventUnloading")
        .map(|value| value.as_bool().ok_or("PreventUnloading must be true or false."))
        .transpose()?
        .unwrap_or(false);
    let number = |key: &str| -> Result<String> {
        if !v[key].as_f64().is_some_and(|x| x >= 0.0 && (x as f32).is_finite()) {
            return Err(format!("Missing or invalid numeric {key} in PluginInfo.json."));
        }
        tokens.get(key).cloned().ok_or_else(|| "Unsupported metadata layout.".into())
    };
    // AsaApi 2.11 substitutes 1.00f if Version is absent. That says nothing
    // about the actual package, so never use that fallback for update review.
    if v.get("Version").is_none() {
        return Err("No published Version. ArkAPI defaults to 1.00 when this field is missing. Request the publisher’s PluginInfo.json before managing this plugin.".into());
    }
    p.version = number("Version")?;
    if v.get("MinApiVersion").is_some() {
        p.min_api_version = number("MinApiVersion")?
    }
    p.full_name = v["FullName"].as_str().unwrap_or_default().chars().take(128).collect();
    p.description = v["Description"].as_str().unwrap_or_default().chars().take(2048).collect();
    if let Some(deps) = v.get("Dependencies") {
        let deps = deps.as_array().ok_or("Dependencies must be a list of plugin names.")?;
        if deps.len() > 256 {
            return Err("More than 256 declared dependencies.".into());
        }
        for d in deps {
            let name = d
                .as_str()
                .filter(|s| valid(s) && !s.contains('.'))
                .ok_or("Unsupported dependency declaration.")?;
            p.dependencies.push(name.to_string());
        }
    }
    Ok(())
}
pub(super) fn essential(root: &Path) -> Result<BTreeSet<String>> {
    let mut set = BTreeSet::new();
    let path = root.join("config.json");
    check_path(root, &path)?;
    if !path.try_exists().map_err(err)? {
        return Ok(set);
    }
    let bytes = read(&path, MAX_META)?;
    let (v, _) = json(&crate::ini::decode_checked(&bytes).map_err(err)?)?;
    if let Some(policy) = v.pointer("/settings/EssentialPlugins") {
        if !policy.is_object() {
            return Err("Unknown EssentialPlugins policy.".into());
        }
        if policy
            .get("Enable")
            .map(|v| v.as_bool().ok_or("Unknown EssentialPlugins policy."))
            .transpose()?
            .unwrap_or(false)
        {
            let Some(plugins) = policy.get("Plugins") else { return Ok(set) };
            for name in plugins.as_array().ok_or("Invalid essential plugin list.")? {
                set.insert(
                    name.as_str()
                        .filter(|s| valid(s))
                        .ok_or("Unknown essential plugin name.")?
                        .to_ascii_lowercase(),
                );
            }
        }
    }
    Ok(set)
}
pub(super) fn check_pe(file: &mut (impl Read + Seek)) -> Result<()> {
    let error = "The plugin must be a Windows x64 DLL.";
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).map_err(|_| error)?;
    if &dos[..2] != b"MZ" {
        return Err(error.into());
    }
    let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap());
    if !(64..=1 << 20).contains(&offset) {
        return Err(error.into());
    }
    file.seek(SeekFrom::Start(offset.into())).map_err(err)?;
    let mut pe = [0u8; 26];
    file.read_exact(&mut pe).map_err(|_| error)?;
    if pe[..6] != *b"PE\0\0\x64\x86" || pe[23] & 0x20 == 0 || pe[24..26] != [0x0b, 0x02] {
        return Err(error.into());
    }
    Ok(())
}
pub(super) fn graph(plugins: &[Plugin], api: &str) -> Result<()> {
    let mut pending = BTreeMap::new();
    for p in plugins.iter().filter(|p| p.enabled && !p.removed) {
        if !p.warnings.is_empty() {
            return Err(format!("Review {} before changing the enabled plugin set.", p.name));
        }
        if !p.min_api_version.is_empty() {
            let required = p.min_api_version.parse::<f32>().map_err(err)?;
            if required != 0.0 {
                let supported = api
                    .trim()
                    .trim_start_matches(['v', 'V'])
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| {
                        format!(
                            "{} needs ArkAPI {} or later, and the Hub doesn't know which version this server has. Choose Update ArkAPI on the ArkAPI tab, then try again.",
                            p.name, p.min_api_version
                        )
                    })?;
                if supported < required {
                    return Err(format!("{} requires ArkAPI {} or later.", p.name, p.min_api_version));
                }
            }
        }
        if pending.insert(p.name.as_str(), p).is_some() {
            return Err("Duplicate plugin identity.".into());
        }
    }
    // AsaApi's FindPlugin compares names exactly, even on case-insensitive NTFS.
    let mut dependants: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let mut ready = Vec::new();
    for (name, p) in &pending {
        counts.insert(*name, p.dependencies.len());
        if p.dependencies.is_empty() {
            ready.push(*name)
        }
        for dep in &p.dependencies {
            if !pending.contains_key(dep.as_str()) {
                return Err(format!("{name} requires {dep}. Enable it and check the exact folder spelling."));
            }
            dependants.entry(dep).or_default().push(*name);
        }
    }
    while let Some(name) = ready.pop() {
        for child in dependants.get(name).into_iter().flatten() {
            let count = counts.get_mut(child).unwrap();
            *count -= 1;
            if *count == 0 {
                ready.push(*child)
            }
        }
    }
    if let Some((name, _)) = counts.iter().find(|(_, count)| **count > 0) {
        return Err(format!("Resolve the cyclic dependency involving {name}."));
    }
    Ok(())
}
