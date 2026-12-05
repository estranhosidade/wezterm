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
    let key_path = clsid_registry_path(clsid);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // Prefer an existing per-user registration only when it is positively
    // marked as ours. Otherwise, do not create an HKCU override that shadows
    // a foreign machine-wide COM server.
    let key = match hkcu.open_subkey_with_flags(&key_path, KEY_READ | KEY_WRITE) {
        Ok(key) if key_is_wezterm_owned(&key) => key,
        Ok(_) => {
            let existing = super::read_local_server_exe(&hkcu, clsid)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<missing or unreadable LocalServer32>".to_string());
            return Err(anyhow::anyhow!(
                "OpenConsole CLSID {} already has a non-WezTerm HKCU registration ({}); refusing to overwrite it",
                clsid,
                existing
            ));
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {
            let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
            match hklm.open_subkey_with_flags(&key_path, KEY_READ) {
                Ok(_) => {
                    let existing = super::read_local_server_exe(&hklm, clsid)
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "<missing or unreadable LocalServer32>".to_string());
                    return Err(anyhow::anyhow!(
                        "OpenConsole CLSID {} is already registered machine-wide ({}); refusing to shadow it with an HKCU registration",
                        clsid,
                        existing
                    ));
                }
                Err(ref machine_error)
                    if machine_error.kind() == std::io::ErrorKind::NotFound =>
                {
                    hkcu.create_subkey(&key_path)
                        .map(|(key, _)| key)
                        .map_err(|e| anyhow::anyhow!(
                            "creating HKCU\\{}: {}",
                            key_path,
                            e
                        ))?
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "checking HKLM\\{} before creating a per-user fallback: {}",
                        key_path,
                        e
                    ));
                }
            }
        }
        Err(e) => {
            return Err(anyhow::anyhow!(
                "opening HKCU\\{} before fallback registration: {}",
                key_path,
                e
            ));
        }
    };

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

    // Ownership is written only after proving this key is ours or newly
    // created. Disable can recognize a partially-written registration safely.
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
