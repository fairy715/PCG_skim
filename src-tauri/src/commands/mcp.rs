//! Settings for the Claude mail connector (fork addition, see `crate::mcp`):
//! the on/off switch, and adding Shiba Mail to Claude Desktop's configuration.

use crate::error::{Result, SkimError};
use crate::mcp::{ENABLED_KEY, FLAG, ORGANIZE_KEY, SERVER_NAME};
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tauri::State;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    /// Claude may read mail.
    pub enabled: bool,
    /// Claude may also mark, star, archive and file mail.
    pub organize: bool,
    /// Claude Desktop is installed for this user.
    pub claude_desktop_found: bool,
    /// Claude Desktop's configuration already starts this app as a connector.
    pub claude_desktop_added: bool,
    /// The command that starts the connector, for Claude Code and others.
    pub command: String,
}

fn exe() -> Result<PathBuf> {
    std::env::current_exe().map_err(|e| SkimError::other("io", e.to_string()))
}

/// Claude Desktop's data folders for this user. The Microsoft Store build
/// keeps its own copy inside its package folder.
fn claude_desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("Claude"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let packages = PathBuf::from(local).join("Packages");
            if let Ok(entries) = std::fs::read_dir(&packages) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with("Claude_") {
                        dirs.push(
                            entry
                                .path()
                                .join("LocalCache")
                                .join("Roaming")
                                .join("Claude"),
                        );
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("Claude"),
            );
        }
    }
    dirs.into_iter().filter(|d| d.is_dir()).collect()
}

const CONFIG_FILE: &str = "claude_desktop_config.json";

/// The configuration with this app added as a connector. `None` when the
/// existing file is not JSON we understand: it is left alone then.
fn with_connector(existing: Option<&str>, exe: &Path) -> Option<Value> {
    let mut config: Value = match existing {
        Some(text) if !text.trim().is_empty() => serde_json::from_str(text).ok()?,
        _ => json!({}),
    };
    let root = config.as_object_mut()?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    servers.insert(
        SERVER_NAME.to_string(),
        json!({ "command": exe.to_string_lossy(), "args": [FLAG] }),
    );
    Some(config)
}

fn is_added(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(CONFIG_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|c| c["mcpServers"][SERVER_NAME].is_object())
}

#[tauri::command]
pub async fn mcp_status(state: State<'_, AppState>) -> Result<McpStatus> {
    let (enabled, organize) = state
        .db
        .read("mcp_status", |conn| {
            let on =
                |key| crate::db::queries::get_setting(conn, key).map(|v| v.as_deref() == Some("1"));
            Ok((on(ENABLED_KEY)?, on(ORGANIZE_KEY)?))
        })
        .await?;
    let dirs = claude_desktop_dirs();
    let exe = exe()?;
    Ok(McpStatus {
        enabled,
        organize,
        claude_desktop_found: !dirs.is_empty(),
        claude_desktop_added: !dirs.is_empty() && dirs.iter().all(|d| is_added(d)),
        command: format!("\"{}\" {FLAG}", exe.display()),
    })
}

#[tauri::command]
pub async fn mcp_set_enabled(state: State<'_, AppState>, enabled: bool) -> Result<()> {
    state
        .db
        .call(move |conn| {
            crate::db::queries::set_setting(conn, ENABLED_KEY, if enabled { "1" } else { "0" })
        })
        .await
}

/// Also let Claude organize mail (`organize_emails`), or stop it.
#[tauri::command]
pub async fn mcp_set_organize(state: State<'_, AppState>, enabled: bool) -> Result<()> {
    state
        .db
        .call(move |conn| {
            crate::db::queries::set_setting(conn, ORGANIZE_KEY, if enabled { "1" } else { "0" })
        })
        .await
}

/// Add this app to Claude Desktop's connectors. The previous file is kept
/// beside it as `.bak`; a file that is not valid JSON is not touched.
#[tauri::command]
pub fn mcp_add_to_claude_desktop() -> Result<()> {
    let dirs = claude_desktop_dirs();
    if dirs.is_empty() {
        return Err(SkimError::other(
            "claude_not_found",
            "Claude Desktop is not installed for this user.",
        ));
    }
    let exe = exe()?;
    dirs.iter().try_for_each(|dir| add_connector(dir, &exe))
}

fn add_connector(dir: &Path, exe: &Path) -> Result<()> {
    let path = dir.join(CONFIG_FILE);
    let unreadable = || {
        SkimError::other(
            "claude_config",
            format!(
                "{} could not be read, so it was left unchanged.",
                path.display()
            ),
        )
    };
    // Only a file that is not there may be started afresh. One that is
    // locked, or not in UTF-8, holds the user's other connectors.
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err(unreadable()),
    };
    let config = with_connector(existing.as_deref(), exe).ok_or_else(unreadable)?;
    // Pressed again, the file is our own work: the copy to keep is the
    // one from before.
    if let Some(existing) = existing.as_deref().filter(|_| !is_added(dir)) {
        std::fs::write(dir.join(format!("{CONFIG_FILE}.bak")), existing)?;
    }
    let text = serde_json::to_string_pretty(&config)
        .map_err(|e| SkimError::other("claude_config", e.to_string()))?;
    let tmp = dir.join(format!("{CONFIG_FILE}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connector_is_added_beside_existing_settings() {
        let exe = Path::new(r"C:\Apps\Shiba Mail\Shiba Mail.exe");
        let config = with_connector(
            Some(r#"{"mcpServers":{"other":{"command":"x"}},"theme":"dark"}"#),
            exe,
        )
        .unwrap();
        assert_eq!(config["theme"], "dark");
        assert_eq!(config["mcpServers"]["other"]["command"], "x");
        assert_eq!(
            config["mcpServers"][SERVER_NAME]["command"],
            r"C:\Apps\Shiba Mail\Shiba Mail.exe"
        );
        assert_eq!(config["mcpServers"][SERVER_NAME]["args"][0], FLAG);
        // Nothing there yet, or an empty file: a fresh configuration.
        assert!(with_connector(None, exe).unwrap()["mcpServers"][SERVER_NAME].is_object());
        assert!(with_connector(Some("  "), exe).is_some());
        // Not JSON, or not an object: left alone.
        assert!(with_connector(Some("{oops"), exe).is_none());
        assert!(with_connector(Some("[1]"), exe).is_none());
        assert!(with_connector(Some(r#"{"mcpServers":3}"#), exe).is_none());
    }

    #[test]
    fn a_configuration_that_cannot_be_read_is_never_replaced() {
        let dir = std::env::temp_dir().join(format!("skim-claude-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, bak) = (
            dir.join(CONFIG_FILE),
            dir.join(format!("{CONFIG_FILE}.bak")),
        );
        let exe = Path::new("shiba.exe");
        // Saved by Notepad as UTF-16: ours to leave alone.
        let utf16 = b"\xff\xfe{\0}\0";
        std::fs::write(&path, utf16).unwrap();
        assert_eq!(
            add_connector(&dir, exe).unwrap_err().code(),
            "claude_config"
        );
        assert_eq!(std::fs::read(&path).unwrap(), utf16);
        // Pressed twice: the copy is still the file from before.
        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        add_connector(&dir, exe).unwrap();
        add_connector(&dir, exe).unwrap();
        assert!(is_added(&dir));
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            r#"{"theme":"dark"}"#
        );
        // No file yet.
        std::fs::remove_file(&path).unwrap();
        add_connector(&dir, exe).unwrap();
        assert!(is_added(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
