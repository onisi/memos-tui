use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

/// A saved view: a name and a Memos filter expression (the same CEL as the web UI).
#[derive(Deserialize, Clone)]
pub struct View {
    pub name: String,
    pub filter: String,
}

#[derive(Deserialize, Default)]
struct File {
    #[serde(default, rename = "view")]
    views: Vec<View>,
}

/// `~/.config/memos-tui/views.toml`
pub fn path() -> Option<PathBuf> {
    // Windows has no HOME by default; its home folder is USERPROFILE.
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".config/memos-tui/views.toml"))
}

/// Views from the config file. A missing file means no views; a broken file is an error.
pub fn load() -> Result<Vec<View>> {
    let Some(p) = path() else {
        return Ok(Vec::new());
    };
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("{} を読めません", p.display())),
    };
    let file: File =
        toml::from_str(&text).with_context(|| format!("{} の形式が不正です", p.display()))?;
    Ok(file.views)
}
