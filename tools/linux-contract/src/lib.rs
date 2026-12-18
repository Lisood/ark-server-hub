//! Shared by the stub programs.

/// Every private-use character the app's screens name, which only an icon font can draw.
pub fn icons() -> Vec<char> {
    let sources = [include_str!("../../../src/ui/theme.rs"), include_str!("../../../src/ui/title_bar.rs"), include_str!("../../../src/ui/mods.rs")];
    sorted(sources.iter().flat_map(|text| characters(text)).filter(private_use).collect())
}

/// The range's own two ends are left out, as a test of the app names them.
fn private_use(c: &char) -> bool {
    ('\u{E001}'..'\u{F8FF}').contains(c)
}

fn sorted(mut list: Vec<char>) -> Vec<char> {
    list.sort();
    list.dedup();
    list
}

/// The characters in a source file that aren't plain ASCII, typed as they are or as an escape.
fn characters(text: &str) -> Vec<char> {
    let code: String = text.lines().filter(|line| !line.trim_start().starts_with("//")).flat_map(|line| [line, "\n"]).collect();
    let escaped = code.split("\\u{").skip(1).filter_map(|rest| char::from_u32(u32::from_str_radix(rest.split('}').next()?, 16).ok()?));
    escaped.chain(code.chars()).filter(|c| !c.is_ascii() && !c.is_control()).collect()
}

/// A deliberate panic, for resolving a stripped program's stack with its kept symbols. Frames are addresses and
/// `fn main`'s address gives the load address, as in the app's own panic hook.
#[inline(never)]
pub fn deliberate_panic(main: usize) {
    std::panic::set_hook(Box::new(move |info| eprintln!("{info}\nmain {main:#x}\n{:#}", std::backtrace::Backtrace::force_capture())));
    panic!("deliberate panic");
}

#[cfg(all(test, feature = "desktop"))]
mod tests {
    use super::*;
    use eframe::egui::{
        epaint::text::{Fonts, TextOptions},
        FontDefinitions, FontId,
    };

    fn missing(list: &[char]) -> Vec<char> {
        let mut fonts = Fonts::new(TextOptions::default(), FontDefinitions::default());
        list.iter().copied().filter(|&c| !fonts.with_pixels_per_point(1.0).has_glyph(&FontId::proportional(14.0), c)).collect()
    }

    fn screens() -> Vec<char> {
        let files = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../src/ui")).unwrap();
        let files = files.map(|file| file.unwrap().path()).filter(|path| path.extension().is_some_and(|e| e == "rs"));
        sorted(files.flat_map(|path| characters(&std::fs::read_to_string(path).unwrap())).collect())
    }

    /// Why the Linux desktop has to ship an icon font: the fonts egui brings have none of the app's icons.
    #[test]
    fn egui_fonts_have_none_of_the_icons() {
        let icons = icons();
        println!("icons {}", icons.len());
        assert!(icons.len() > 30);
        assert!(missing(&['A', 'z', '0']).is_empty(), "the check itself");
        assert_eq!(missing(&icons), icons);
    }

    /// Another file naming an icon has to join `icons`.
    #[test]
    fn the_icons_come_from_three_files() {
        assert_eq!(screens().into_iter().filter(private_use).collect::<Vec<_>>(), icons());
    }

    /// The other characters the screens name, tests and all. Only printed: a shipped text font decides them.
    #[test]
    fn other_characters() {
        let used: Vec<char> = screens().into_iter().filter(|c| !private_use(c)).collect();
        println!("other {} missing {:?}", used.len(), missing(&used));
    }
}
