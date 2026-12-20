//! One flat plugin or a matching wrapper, optionally under its server-relative
//! installation path. Never load a DLL or run an installer.
use super::*;
use std::io::{Cursor, Seek};
const MAX_COMPRESSED: u64 = 256 << 20;
const MAX_EXPANDED: u64 = 1 << 30;
const MAX_ENTRIES: usize = 4096;

/// Bound directory allocation before the ZIP library indexes a potentially
/// hostile central directory. The supported packages fit ordinary single-disk ZIP.
pub(super) fn preflight(file: &mut File, size: u64) -> Result<()> {
    const ERR: &str = "Use a single-disk ZIP with at most 4,096 entries and 8 MiB of directory metadata.";
    let tail_len = size.min(22 + 65535);
    file.seek(io::SeekFrom::End(-(tail_len as i64))).map_err(err)?;
    let mut tail = vec![0; tail_len as usize];
    file.read_exact(&mut tail).map_err(err)?;
    let end = tail.windows(22).rposition(|w| w.starts_with(b"PK\x05\x06")).ok_or(ERR)?;
    let footer = &tail[end..];
    let word = |at: usize| u16::from_le_bytes([footer[at], footer[at + 1]]) as usize;
    let long = |at: usize| u32::from_le_bytes(footer[at..at + 4].try_into().unwrap()) as u64;
    if word(4) != 0
        || word(6) != 0
        || word(8) != word(10)
        || word(10) > MAX_ENTRIES
        || long(12) > 8 << 20
        || long(16) + long(12) != size - footer.len() as u64
        || word(20) + 22 != footer.len()
    {
        return Err(ERR.into());
    }
    file.rewind().map_err(err)?;
    Ok(())
}

pub(crate) fn inspect_zip(path: &Path) -> Result<Package> {
    unpack(path, None, None)
}

// Match only known tails of the install layout. Never extract the wrapper
// itself or let a second sibling under Plugins become part of this package.
pub(super) fn dll_layout(path: &str) -> Result<(String, String)> {
    let (prefix, leaf) = path
        .rsplit_once('/')
        .map_or(("", path), |(_, leaf)| (&path[..path.len() - leaf.len()], leaf));
    let name = leaf.get(..leaf.len().saturating_sub(4)).ok_or("Invalid DLL filename.")?;
    if !leaf.to_ascii_lowercase().ends_with(".dll")
        || !valid(name)
        || name.contains('.')
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "asaapi" | "arkapi" | "version" | "winmm" | "dinput8"
        )
    {
        return Err("Use a dot-free plugin name and a matching DLL. Loader files are forbidden.".into());
    }
    if !prefix.is_empty() {
        let base = prefix
            .strip_suffix(&format!("{name}/"))
            .ok_or("The plugin DLL and wrapper folder must match.")?;
        if ![
            "",
            "Plugins/",
            "ArkApi/Plugins/",
            "Win64/ArkApi/Plugins/",
            "Binaries/Win64/ArkApi/Plugins/",
            "ShooterGame/Binaries/Win64/ArkApi/Plugins/",
        ]
        .iter()
        .any(|allowed| base.eq_ignore_ascii_case(allowed))
        {
            return Err("Use one matching plugin folder, optionally under ArkApi/Plugins.".into());
        }
    }
    Ok((name.into(), prefix.into()))
}

pub(super) fn unpack(path: &Path, dest: Option<&Path>, expected: Option<&str>) -> Result<Package> {
    let mut file = ordinary_file(path)?;
    let size = file.metadata().map_err(err)?.len();
    if size > MAX_COMPRESSED {
        return Err("Choose a ZIP no larger than 256 MiB.".into());
    }
    let (sha256, measured) = hashing::sha256_of(&mut file).map_err(err)?;
    if size != measured || expected.is_some_and(|s| s != sha256) {
        return Err("The ZIP changed after review. Inspect it again.".into());
    }
    preflight(&mut file, size)?;
    let mut archive = zip::ZipArchive::new(&mut file).map_err(err)?;
    if archive.has_duplicate_names() || archive.len() > MAX_ENTRIES {
        return Err("Duplicate ZIP names or more than 4,096 entries.".into());
    }
    let mut names: BTreeMap<String, (String, bool)> = BTreeMap::new();
    let mut dll = None;
    let mut total = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(err)?;
        let path = entry.name().map_err(err)?.replace('\\', "/");
        let parts = path.strip_suffix('/').unwrap_or(&path).split('/').collect::<Vec<_>>();
        if path.len() > 1024
            || entry.enclosed_name().is_none()
            || entry.is_symlink()
            || parts.len() > 16
            || parts.iter().any(|s| !valid(s))
            || entry
                .unix_mode()
                .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000 | 0o040000))
        {
            return Err("Unsupported or unsafe ZIP path. Use ordinary files and portable names.".into());
        }
        for end in 1..=parts.len() {
            let name = parts[..end].join("/");
            let key = name.to_ascii_lowercase();
            let directory = end < parts.len() || entry.is_dir();
            if let Some((previous, is_dir)) = names.get(&key) {
                if !directory || !*is_dir || *previous != name {
                    return Err("The ZIP has ambiguous case or file/directory collisions.".into());
                }
            } else {
                names.insert(key, (name, directory));
            }
        }
        if entry.is_dir() {
            if entry.size() != 0 {
                return Err("A ZIP directory contains data.".into());
            }
            continue;
        }
        if entry.size() > MAX_EXPANDED - total || entry.size() > 100 * entry.compressed_size().min(MAX_COMPRESSED) {
            return Err("ZIP exceeds 1 GiB expanded or the 100× expansion limit.".into());
        }
        total += entry.size();
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".dll") {
            if dll.is_some() {
                return Err("Expected one plugin DLL. Separate packages and library bundles require manual review.".into());
            }
            let (name, prefix) = dll_layout(&path)?;
            dll = Some((name, path.clone(), prefix));
        } else if lower.rsplit('/').next() != Some("license")
            && (!matches!(
                lower.rsplit('.').next(),
                Some(
                    "ini"
                        | "json"
                        | "txt"
                        | "md"
                        | "png"
                        | "jpg"
                        | "jpeg"
                        | "csv"
                        | "xml"
                        | "yaml"
                        | "yml"
                        | "toml"
                        | "pdb"
                        | "lib"
                        | "dat"
                        | "bin"
                )
            ) || lower.ends_with("offsetcrash.json"))
        {
            return Err(format!(
                "Unsupported plugin package file {path}. Remove installers, scripts, databases and crash markers."
            ));
        }
    }
    if total > 100 * size {
        return Err("The ZIP expands by more than 100×.".into());
    }
    if let Some(dir) = dest {
        if space(dir)? < total * 2 {
            return Err("Not enough space for the expanded package and plugin candidate.".into());
        }
    }
    let (name, dll, prefix) = dll.ok_or("The package is missing its plugin DLL.")?;
    let mut files = Vec::new();
    let mut plugin = Plugin::default();
    let mut changelog: Option<(usize, Changelog)> = None;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(err)?;
        let path = entry.name().map_err(err)?.replace('\\', "/");
        if entry.is_dir() && prefix.starts_with(&path) {
            continue;
        }
        let rel = path
            .strip_prefix(&prefix)
            .ok_or("Files outside the plugin wrapper are unsupported.")?;
        if entry.is_dir() {
            continue;
        }
        // Permissions bundles an import library for developers. Verify its
        // archive entry and size like every other file, but never deploy it.
        let developer_lib = rel.to_ascii_lowercase().ends_with(".lib");
        if developer_lib && !rel.eq_ignore_ascii_case(&format!("ONLY FOR DEVELOPERS/{name}.lib")) {
            return Err(format!("Unsupported library in plugin package: {rel}"));
        }
        let is_info = rel.eq_ignore_ascii_case("PluginInfo.json");
        let is_config = settings(rel);
        let changelog_match = changelog_rank(rel);
        let limit = if is_info {
            MAX_META
        } else if is_config {
            MAX_CONFIG
        } else {
            MAX_EXPANDED
        };
        if entry.size() > limit {
            return Err(format!("{rel} exceeds the {limit} byte limit."));
        }
        let mut output: Box<dyn Write> = if let Some(dir) = dest.filter(|_| !developer_lib) {
            let target = dir.join(rel);
            check_path(dir, &target)?;
            fs::create_dir_all(target.parent().unwrap()).map_err(err)?;
            Box::new(File::create_new(target).map_err(err)?)
        } else {
            Box::new(io::sink())
        };
        let cap = if path == dll {
            (1 << 20) + 26
        } else if is_info || is_config {
            limit
        } else if changelog_match.is_some() {
            MAX_CHANGELOG + 1
        } else {
            0
        };
        let mut head = Vec::new();
        let expected_len = entry.size();
        entry.by_ref().take(cap.min(expected_len)).read_to_end(&mut head).map_err(err)?;
        output.write_all(&head).map_err(err)?;
        let copied =
            head.len() as u64 + io::copy(&mut entry.by_ref().take(expected_len - head.len() as u64 + 1), &mut output).map_err(err)?;
        if copied != expected_len {
            return Err("Incomplete ZIP entry.".into());
        }
        if developer_lib {
            continue;
        }
        if path == dll {
            metadata::check_pe(&mut Cursor::new(head))?
        } else if is_info {
            metadata::parse(&head, &mut plugin)?
        } else if is_config {
            metadata::check_config(rel, &crate::ini::decode_checked(&head).map_err(err)?)?
        } else if let Some(rank) = changelog_match {
            if changelog.as_ref().is_none_or(|(best, _)| rank < *best) {
                let oversize = expected_len > MAX_CHANGELOG;
                let slice = if head.len() as u64 > MAX_CHANGELOG {
                    &head[..MAX_CHANGELOG as usize]
                } else {
                    &head
                };
                if let Some(parsed) = decode_changelog(rel, slice, oversize) {
                    changelog = Some((rank, parsed));
                }
            }
        }
        files.push(rel.to_owned());
    }
    if plugin.version.is_empty() {
        return Err("Missing PluginInfo.json.".into());
    }
    drop(archive);
    if expected.is_some() {
        file.rewind().map_err(err)?;
        if hashing::sha256_of(&mut file).map_err(err)?.0 != sha256 {
            return Err("ZIP changed during extraction.".into());
        }
    }
    files.sort();
    Ok(Package {
        name,
        version: plugin.version,
        sha256,
        min_api_version: plugin.min_api_version,
        dependencies: plugin.dependencies,
        files,
        size: total,
        changelog: changelog.map(|(_, parsed)| parsed),
    })
}
