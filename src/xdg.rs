//! The same folders on every OS (also macOS): $XDG_* or ~/.config, ~/.local/share, ~/.cache,
//! so the config, the index and the copies pushed by `sb replicate` are always in the same place.
use std::path::PathBuf;

fn base(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(default)
        })
}

pub fn config() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config").join("scrollback")
}
pub fn data() -> PathBuf {
    base("XDG_DATA_HOME", ".local/share").join("scrollback")
}
pub fn cache() -> PathBuf {
    base("XDG_CACHE_HOME", ".cache").join("scrollback")
}
