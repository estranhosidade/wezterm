//! Register our bundled OpenConsole.exe as the ConPTY host for handoff.
//! This fallback ensures handoff works on systems without Windows Terminal.

use std::path::{Path, PathBuf};
use winreg::enums::*;
use winreg::RegKey;

use super::{
    clsid_registry_path, key_is_wezterm_owned, WEZTERM_OWNED_VALUE,
    WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID,
};

/// Find the bundled OpenConsole.exe next to the current exe, or in a
/// cargo `target/{debug,release}` directory above it (for dev builds).
pub fn resolve_bundled_openconsole_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();

    let candidate = exe_dir.join("OpenConsole.exe");
    if candidate.exists() {
        return Some(candidate);
    }

    let mut dir: &Path = exe_dir.as_path();
    while let Some(parent) = dir.parent() {
        let target_dir = parent.join("target");
        if target_dir.is_dir() {
            for profile in ["debug", "release"] {
                let candidate = target_dir.join(profile).join("OpenConsole.exe");
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
        dir = parent;
    }

    None
}

/// Register the bundled OpenConsole.exe under its CLSID in HKCU.
/// Skips if a foreign server is already registered (ownership check).
/// Refreshes the path if our own registration points at a stale location.
pub fn register_openconsole_fallback() -> anyhow::Result<()> {
    let bundled = resolve_bundled_openconsole_path()
        .filter(|path| path.is_file())
        .ok_or_else(|| anyhow::anyhow!(
            "bundled OpenConsole.exe is missing; refusing to register an unusable fallback"
        ))?;

    let clsid = WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key_path = clsid_registry_path(clsid);
    let (key, disposition) = hkcu
        .create_subkey(&key_path)
        .map_err(|e| anyhow::anyhow!("creating HKCU\\{}: {}", key_path, e))?;

    // Check the key itself, not whether its referenced EXE happens to exist.
    // A foreign class with a stale/missing LocalServer32 path is still foreign.
    if disposition != REG_CREATED_NEW_KEY && !key_is_wezterm_owned(&key) {
        let existing = super::read_local_server_exe(&hkcu, clsid)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<missing or unreadable LocalServer32>".to_string());
        return Err(anyhow::anyhow!(
            "OpenConsole CLSID {} already has a non-WezTerm HKCU registration ({}); refusing to overwrite it",
            clsid,
            existing
        ));
    }

    if let Some(existing) = read_wezterm_owned_path(clsid) {
        if existing == bundled {
            log::info!(
                "Bundled OpenConsole.exe already registered at {}; skipping fallback",
                existing.display()
            );
            return Ok(());
        }
        log::info!(
            "Refreshing WezTerm-owned OpenConsole fallback from {} to {}",
            existing.display(),
            bundled.display()
        );
    }

    // Ownership is written only after proving this key is new or ours. This
    // lets disable clean up a partial registration without touching foreign
    // CLSIDs.
    key.set_value(WEZTERM_OWNED_VALUE, &1u32)
        .map_err(|e| anyhow::anyhow!("writing WezTermOwned marker: {}", e))?;
    key.set_value("", &"WezTerm-bundled OpenConsole (Microsoft MIT-licensed)")
        .map_err(|e| anyhow::anyhow!("writing CLSID default value: {}", e))?;
    let (local_server, _) = key
        .create_subkey("LocalServer32")
        .map_err(|e| anyhow::anyhow!("creating LocalServer32: {}", e))?;
    let value = format!("\"{}\"", bundled.display());
    local_server
        .set_value("", &value)
        .map_err(|e| anyhow::anyhow!("writing LocalServer32 value: {}", e))?;

    log::info!(
        "Registered bundled OpenConsole.exe at {} (HKCU\\Software\\Classes\\CLSID\\{}\\LocalServer32)",
        bundled.display(),
        clsid
    );
    Ok(())
}

/// Read the LocalServer32 path we wrote under this CLSID in HKCU.
/// Returns `None` if the key is absent, lacks our ownership marker, or
/// has no readable LocalServer32 value.
fn read_wezterm_owned_path(clsid: &str) -> Option<PathBuf> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey_with_flags(clsid_registry_path(clsid), KEY_READ)
        .ok()?;
    let owned: u32 = key.get_value(WEZTERM_OWNED_VALUE).ok()?;
    if owned == 0 {
        return None;
    }
    let local_server = key.open_subkey("LocalServer32").ok()?;
    let value: String = local_server.get_value("").ok()?;
    Some(PathBuf::from(super::extract_exe_token(&value)))
}
