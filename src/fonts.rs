//! The platform's typefaces and the icon codes that match them: Windows reads its own fonts,
//! Linux uses the ones bundled in `assets/fonts` (see its README).
use eframe::egui::{self, FontFamily};

/// Glyphs for button labels and other text, from the platform's icon font.
pub mod icon {
    macro_rules! icons {
        ($($name:ident: $segoe:literal, $bootstrap:literal;)*) => {
            $(
                #[cfg(windows)]
                pub const $name: &str = $segoe;
                #[cfg(not(windows))]
                pub const $name: &str = $bootstrap;
            )*

            #[cfg(test)]
            pub(crate) const ALL: &[(&str, &str)] = &[$((stringify!($name), $name)),*];
            #[cfg(test)]
            pub(crate) const BOTH: &[(&str, &str)] = &[$(($segoe, $bootstrap)),*];
        };
    }

    // Segoe, then Bootstrap Icons (see assets/fonts/README.md).
    icons! {
        ADD: "\u{E710}", "\u{F64D}";
        ADMIN: "\u{EA18}", "\u{F536}";
        ALERTS: "\u{EA8F}", "\u{F18A}";
        API: "\u{E943}", "\u{F4F7}";
        BACKUPS: "\u{E7B8}", "\u{F10D}";
        BACKUP_RESTORE: "\u{E81C}", "\u{F292}";
        BANNED: "\u{E8F8}", "\u{F6B6}";
        CHECK_FILES: "\u{E90F}", "\u{F360}";
        COPY: "\u{E8C8}", "\u{F759}";
        DOCUMENT: "\u{E8A5}", "\u{F392}";
        FOLDER: "\u{E838}", "\u{F3D8}";
        HOSTS: "\u{E977}", "\u{F6A6}";
        IMPORT: "\u{E8B5}", "\u{F1BC}";
        SEARCH: "\u{E721}", "\u{F52A}";
        STATS: "\u{E9D2}", "\u{F17E}";
        TOOLS: "\u{EC7A}", "\u{F2C6}";
        CHECK: "\u{E73E}", "\u{F633}";
        CHEVRON_LEFT: "\u{E76B}", "\u{F284}";
        CHEVRON_RIGHT: "\u{E76C}", "\u{F285}";
        CLOSE: "\u{E711}", "\u{F659}";
        CONSOLE: "\u{E756}", "\u{F5C3}";
        ERROR: "\u{EA39}", "\u{F623}";
        HELP: "\u{E9CE}", "\u{F505}";
        HOME: "\u{E80F}", "\u{F425}";
        INFO: "\u{E946}", "\u{F431}";
        LAUNCH: "\u{E7C1}", "\u{F845}";
        LIVE: "\u{E945}", "\u{F66B}";
        LIST: "\u{E8FD}", "\u{F478}";
        LOGS: "\u{E9F9}", "\u{F38B}";
        MESSAGES: "\u{E8BD}", "\u{F252}";
        MODS: "\u{EA86}", "\u{F503}";
        OVERVIEW: "\u{F246}", "\u{F580}";
        PEOPLE: "\u{E716}", "\u{F4D0}";
        PIN: "\u{E718}", "\u{F4EB}";
        PINNED: "\u{E840}", "\u{F4EA}";
        REFRESH: "\u{E72C}", "\u{F116}";
        SAVE: "\u{E74E}", "\u{F7D8}";
        SCHEDULE: "\u{E787}", "\u{F1E8}";
        SETTINGS: "\u{E713}", "\u{F3E5}";
        SLIDERS: "\u{E9E9}", "\u{F56B}";
        STAR: "\u{E734}", "\u{F588}";
        STARRED: "\u{E735}", "\u{F586}";
        START: "\u{E768}", "\u{F4F4}";
        STOP: "\u{E71A}", "\u{F592}";
        UPDATE: "\u{E896}", "\u{F30A}";
        WARNING: "\u{E7BA}", "\u{F33B}";
        WEB: "\u{E774}", "\u{F620}";
        MINIMIZE: "\u{E921}", "\u{F63B}";
        MAXIMIZE: "\u{E922}", "\u{F584}";
        RESTORE: "\u{E923}", "\u{F3DD}";
        WINDOW_CLOSE: "\u{E8BB}", "\u{F62A}";
    }
}

// Includes aliases for the Windows code points so a stripped-down Windows install
// can use the same small fallback as Linux, including the window controls.
const ICON_FONT: &[u8] = include_bytes!("../assets/fonts/bootstrap-icons-subset.ttf");

/// Prefer Windows' own typeface.
/// The built-in type stays behind it, for any PC without these files.
#[cfg(windows)]
pub(crate) fn definitions(semibold: FontFamily) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    let folder = std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into())).join("Fonts");
    let read = |file: &str| {
        std::fs::read(folder.join(file))
            .ok()
            .map(|bytes| std::sync::Arc::new(egui::FontData::from_owned(bytes)))
    };
    let mut heavy = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Some(regular) = read("segoeui.ttf") {
        fonts.font_data.insert("Segoe UI".into(), regular);
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "Segoe UI".into());
        heavy.insert(0, "Segoe UI".into());
    }
    // Fluent icons on Windows 11, and the same codes in the older font on Windows 10.
    let native = read("SegoeIcons.ttf").or_else(|| read("segmdl2.ttf"));
    let subset = if let Some(icons) = native {
        fonts.font_data.insert("Icons".into(), icons);
        "Missing icons"
    } else {
        "Icons"
    };
    fonts.font_data.insert(subset.into(), egui::FontData::from_static(ICON_FONT).into());
    // Behind the first font, so the icons never replace a letter.
    for family in [fonts.families.entry(FontFamily::Proportional).or_default(), &mut heavy] {
        family.insert(1, "Icons".into());
        if subset != "Icons" {
            family.insert(2, subset.into());
        }
    }
    if let Some(bold) = read("seguisb.ttf") {
        fonts.font_data.insert("Segoe UI Semibold".into(), bold);
        heavy.insert(0, "Segoe UI Semibold".into());
    }
    fonts.families.insert(semibold, heavy);
    // Windows 11's, then the one every Windows has, for figures and logs.
    if let Some(mono) = read("CascadiaMono.ttf").or_else(|| read("consola.ttf")) {
        fonts.font_data.insert("Windows mono".into(), mono);
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "Windows mono".into());
    }
    fonts
}

#[cfg(not(windows))]
pub(crate) fn definitions(semibold: FontFamily) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    for (name, data) in [
        ("Inter", include_bytes!("../assets/fonts/Inter-Regular.ttf").as_slice()),
        ("Inter Semibold", include_bytes!("../assets/fonts/Inter-SemiBold.ttf").as_slice()),
        ("Icons", ICON_FONT),
    ] {
        fonts.font_data.insert(name.into(), egui::FontData::from_static(data).into());
    }

    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    proportional.insert(0, "Icons".into());
    proportional.insert(0, "Inter".into());
    let mut heavy = proportional.clone();
    heavy.insert(0, "Inter Semibold".into());
    fonts.families.insert(semibold, heavy);
    fonts
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bundled_icons_cover_both_platforms_without_system_fonts() {
        assert!(ICON_FONT.len() <= 10 * 1024);
        let mut definitions = egui::FontDefinitions::default();
        definitions
            .font_data
            .insert("Subset".into(), egui::FontData::from_static(ICON_FONT).into());
        definitions.families.insert(FontFamily::Proportional, vec!["Subset".into()]);
        let ctx = egui::Context::default();
        ctx.set_fonts(definitions);
        let mut output = ctx.run_pass(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                let chars = fonts.characters(&FontFamily::Proportional);
                for &(segoe, bootstrap) in icon::BOTH {
                    for code in [segoe, bootstrap] {
                        assert!(chars.contains_key(&code.parse::<char>().unwrap()), "missing {code:?}");
                    }
                }
            });
        });
        output.textures_delta.clear();
    }
}
