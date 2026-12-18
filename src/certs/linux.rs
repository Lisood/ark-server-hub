//! The root certificates the game needs are checked in Windows' own store. Linux has no such store
//! for the Hub to fill (the capability document lists `certificate store` as lacking), so nothing is
//! reported missing and installing is refused.

pub fn missing() -> Vec<String> {
    Vec::new()
}

pub fn install(_names: &[String]) -> Result<(), String> {
    Err("Installing certificates is only available on Windows".into())
}
