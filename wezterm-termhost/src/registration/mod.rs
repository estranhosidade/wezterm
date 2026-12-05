//! Read/write the Windows Registry keys that control the default
//! terminal selection.
//!
//! The Registry is Windows' hierarchical configuration database (a
//! tree of key-value pairs). At console startup, conhost reads
//! `HKCU\Console\%%Startup\DelegationConsole` / `DelegationTerminal`
//! to find the terminal to delegate to
//! (`microsoft/terminal/src/propslib/DelegationConfig.cpp:233-286`).
//!
//! HKCU (HKEY_CURRENT_USER) is the per-user section. We never write to
//! HKLM (HKEY_LOCAL_MACHINE, system-wide) because doing so can clobber
//! Windows Terminal's MSIX-managed registrations and break console apps.

use std::path::PathBuf;
use winreg::enums::*;
use winreg::RegKey;

#[cfg(test)]
use winapi::shared::guiddef::GUID;

#[cfg(test)]
use super::com_interfaces::CLSID_WezTermTerminalHandoff;

#[cfg(test)]
use super::com_interfaces::guid_to_string;

mod detect;
mod fallback;
mod proxy_stub;

pub(crate) use detect::find_clsid_server_path;
pub use detect::is_wt_installed;
pub use fallback::{register_openconsole_fallback, resolve_bundled_openconsole_path};
pub use proxy_stub::{
    register_proxy_stub_per_user, resolve_proxy_stub_dll_path, TERMHOST_HANDOFF_IIDS,
    WEZTERM_PROXY_STUB_CLSID,
};

pub const WEZTERM_TERMHOST_TERMINAL_CLSID: &str = "{8B7D4E2A-3F5C-4D1B-9A6E-7C2B5F8D1E4A}";

/// The OpenConsole CLSID from Windows Terminal Release (see
/// `microsoft/terminal/src/cascadia/CascadiaPackage/Package.appxmanifest`).
/// [`register_openconsole_fallback`] registers our bundled `OpenConsole.exe`
/// under this CLSID so handoff works without WT. Without any server, console
/// launches crash with `STATUS_DLL_INIT_FAILED` (`0xc0000142`).
pub const WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID: &str = "{2EACA947-7F5F-4CFA-BA87-8F7FBEEFBE69}";

pub(crate) const TERMHOST_LET_WINDOWS_DECIDE: &str = "{00000000-0000-0000-0000-000000000000}";

/// Registry value name that marks entries WezTerm owns. We check this
/// before modifying any registry entry so we never clobber or unregister
/// entries owned by another terminal host.
pub(crate) const WEZTERM_OWNED_VALUE: &str = "WezTermOwned";

/// Backup value names stored next to the Delegation values. They save the
/// previous terminal selection so `disable` can restore it.
const WEZTERM_LAST_CONSOLE: &str = "WezTerm_Last_Console";
const WEZTERM_LAST_TERMINAL: &str = "WezTerm_Last_Terminal";

pub(crate) fn key_is_wezterm_owned(key: &RegKey) -> bool {
    key.get_value::<u32, _>(WEZTERM_OWNED_VALUE).unwrap_or(0) == 1
}

const STARTUP_KEY_PATH: &str = "Console\\%%Startup";

#[derive(Debug, Clone)]
struct TermHostRegistration {
    delegation_console: String,
    delegation_terminal: String,
}

impl Default for TermHostRegistration {
    fn default() -> Self {
        Self {
            delegation_console: WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID.to_string(),
            delegation_terminal: WEZTERM_TERMHOST_TERMINAL_CLSID.to_string(),
        }
    }
}

/// True if both Delegation values match WezTerm's CLSIDs. We check both
/// because a partial match is ambiguous — restoring from partial state
/// would clobber another host's console selection.
fn is_wezterm_default(reg: &TermHostRegistration) -> bool {
    reg.delegation_console
        .eq_ignore_ascii_case(WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID)
        && reg
            .delegation_terminal
            .eq_ignore_ascii_case(WEZTERM_TERMHOST_TERMINAL_CLSID)
}

pub fn register_termhost() -> anyhow::Result<()> {
    register_termhost_with(TermHostRegistration::default())
}

fn read_optional_registry_string(
    key: &RegKey,
    name: &str,
) -> anyhow::Result<Option<String>> {
    match key.get_value::<String, _>(name) {
        Ok(value) => Ok(Some(value)),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("reading registry value {}: {}", name, e)),
    }
}

fn restore_registry_string(
    key: &RegKey,
    name: &str,
    value: &Option<String>,
) -> std::io::Result<()> {
    match value {
        Some(value) => key.set_value(name, value),
        None => match key.delete_value(name) {
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        },
    }
}

fn register_termhost_with(reg: TermHostRegistration) -> anyhow::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (startup, _) = hkcu
        .create_subkey(STARTUP_KEY_PATH)
        .map_err(|e| anyhow::anyhow!("creating HKCU\\{}: {}", STARTUP_KEY_PATH, e))?;

    // Snapshot both values so a failure on the second write cannot leave a
    // mixed console/terminal registration behind.
    let old_console = read_optional_registry_string(&startup, "DelegationConsole")?;
    let old_terminal = read_optional_registry_string(&startup, "DelegationTerminal")?;

    let write_result = (|| -> anyhow::Result<()> {
        startup
            .set_value("DelegationConsole", &reg.delegation_console)
            .map_err(|e| anyhow::anyhow!("writing DelegationConsole: {}", e))?;
        startup
            .set_value("DelegationTerminal", &reg.delegation_terminal)
            .map_err(|e| anyhow::anyhow!("writing DelegationTerminal: {}", e))?;
        Ok(())
    })();

    if let Err(write_error) = write_result {
        let rollback_console =
            restore_registry_string(&startup, "DelegationConsole", &old_console);
        let rollback_terminal =
            restore_registry_string(&startup, "DelegationTerminal", &old_terminal);

        if let Err(rollback_error) = rollback_console {
            return Err(anyhow::anyhow!(
                "updating default terminal failed ({:#}) and DelegationConsole rollback failed ({})",
                write_error,
                rollback_error
            ));
        }
        if let Err(rollback_error) = rollback_terminal {
            return Err(anyhow::anyhow!(
                "updating default terminal failed ({:#}) and DelegationTerminal rollback failed ({})",
                write_error,
                rollback_error
            ));
        }
        return Err(anyhow::anyhow!(
            "updating default terminal failed; the previous Delegation values were restored: {:#}",
            write_error
        ));
    }

    log::info!(
        "Registered as default terminal (console={}, terminal={})",
        reg.delegation_console,
        reg.delegation_terminal
    );
    Ok(())
}

/// Read the current DelegationConsole and DelegationTerminal values from
/// the registry, or return `None` if neither is set.
fn current_registration() -> anyhow::Result<Option<TermHostRegistration>> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let startup = match hkcu.open_subkey_with_flags(STARTUP_KEY_PATH, KEY_READ) {
        Ok(k) => k,
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(anyhow::anyhow!(
                "opening HKCU\\{} for read: {}",
                STARTUP_KEY_PATH,
                e
            ))
        }
    };

    let console = read_optional_registry_string(&startup, "DelegationConsole")?;
    let terminal = read_optional_registry_string(&startup, "DelegationTerminal")?;
    match (console, terminal) {
        (Some(c), Some(t)) => Ok(Some(TermHostRegistration {
            delegation_console: c,
            delegation_terminal: t,
        })),
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(anyhow::anyhow!(
            "only one of DelegationConsole/DelegationTerminal is present; refusing to guess the previous terminal selection"
        )),
    }
}

pub(crate) fn clsid_registry_path(clsid: &str) -> String {
    format!("Software\\Classes\\CLSID\\{}", clsid)
}

/// Save the current DelegationConsole/DelegationTerminal values to
/// WezTerm_Last_* backup entries, so `disable` can restore them later.
///
/// Idempotent: skips if WezTerm is already the default (preserves the
/// original pre-WezTerm backup). Missing values are saved as the null
/// GUID `{0000...}` (meaning "let Windows decide").
pub(crate) fn capture_delegation_backup() -> anyhow::Result<()> {
    let current = current_registration()?;

    // Idempotent: if current default is already WezTerm, don't overwrite
    // the existing backup (which holds the true pre-WezTerm state).
    if let Some(ref reg) = current {
        if is_wezterm_default(reg) {
            return Ok(());
        }
    }

    // Decompose to (console, terminal) strings. None means Windows had no
    // value and is represented by the documented null GUID.
    let (console, terminal) = match current {
        Some(reg) => (reg.delegation_console, reg.delegation_terminal),
        None => (
            TERMHOST_LET_WINDOWS_DECIDE.to_string(),
            TERMHOST_LET_WINDOWS_DECIDE.to_string(),
        ),
    };

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (startup, _) = hkcu
        .create_subkey(STARTUP_KEY_PATH)
        .map_err(|e| anyhow::anyhow!("opening HKCU\\{} for backup: {}", STARTUP_KEY_PATH, e))?;

    // Snapshot any older backup first. If the second new value cannot be
    // written, restore both old values (including their original absence).
    let old_console = read_optional_registry_string(&startup, WEZTERM_LAST_CONSOLE)?;
    let old_terminal = read_optional_registry_string(&startup, WEZTERM_LAST_TERMINAL)?;

    let write_result = (|| -> anyhow::Result<()> {
        startup
            .set_value(WEZTERM_LAST_CONSOLE, &console)
            .map_err(|e| anyhow::anyhow!("writing backup console: {}", e))?;
        startup
            .set_value(WEZTERM_LAST_TERMINAL, &terminal)
            .map_err(|e| anyhow::anyhow!("writing backup terminal: {}", e))?;
        Ok(())
    })();

    if let Err(write_error) = write_result {
        let rollback_console =
            restore_registry_string(&startup, WEZTERM_LAST_CONSOLE, &old_console);
        let rollback_terminal =
            restore_registry_string(&startup, WEZTERM_LAST_TERMINAL, &old_terminal);

        if let Err(rollback_error) = rollback_console {
            return Err(anyhow::anyhow!(
                "capturing previous terminal failed ({:#}) and console-backup rollback failed ({})",
                write_error,
                rollback_error
            ));
        }
        if let Err(rollback_error) = rollback_terminal {
            return Err(anyhow::anyhow!(
                "capturing previous terminal failed ({:#}) and terminal-backup rollback failed ({})",
                write_error,
                rollback_error
            ));
        }
        return Err(anyhow::anyhow!(
            "capturing previous terminal failed; the prior backup was restored: {:#}",
            write_error
        ));
    }

    log::info!(
        "Captured previous default terminal: console={}, terminal={}",
        console,
        terminal
    );
    Ok(())
}

/// Restore DelegationConsole/DelegationTerminal from the saved backup.
/// Returns false when another terminal is now selected. Any missing, partial,
/// or unreadable backup is an error and is preserved for manual recovery.
pub(crate) fn restore_delegation_backup() -> anyhow::Result<bool> {
    let current = current_registration()?;
    let is_default = current.as_ref().map(is_wezterm_default).unwrap_or(false);

    if !is_default {
        log::info!(
            "Current default is not WezTerm; leaving DelegationConsole/DelegationTerminal and backup unchanged"
        );
        return Ok(false);
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let startup = hkcu
        .open_subkey_with_flags(STARTUP_KEY_PATH, KEY_READ)
        .map_err(|e| anyhow::anyhow!(
            "opening HKCU\\{} for backup restore: {}",
            STARTUP_KEY_PATH,
            e
        ))?;
    let console = read_optional_registry_string(&startup, WEZTERM_LAST_CONSOLE)?;
    let terminal = read_optional_registry_string(&startup, WEZTERM_LAST_TERMINAL)?;
    let (console, terminal) = match (console, terminal) {
        (Some(console), Some(terminal)) => (console, terminal),
        (None, None) => {
            return Err(anyhow::anyhow!(
                "previous terminal backup is missing; refusing to replace the current Delegation values"
            ));
        }
        _ => {
            return Err(anyhow::anyhow!(
                "previous terminal backup is partial; refusing to replace the current Delegation values"
            ));
        }
    };

    let reg = TermHostRegistration {
        delegation_console: console.clone(),
        delegation_terminal: terminal.clone(),
    };
    register_termhost_with(reg)?;

    log::info!(
        "Restored previous default terminal: console={}, terminal={}",
        console,
        terminal
    );

    // Delete backups only after the two Delegation values were restored.
    clear_delegation_backup()?;
    Ok(true)
}

/// Delete the WezTerm_Last_Console and WezTerm_Last_Terminal backup values.
/// Idempotent: no-op if absent.
pub(crate) fn clear_delegation_backup() -> anyhow::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let startup = hkcu
        .open_subkey_with_flags(STARTUP_KEY_PATH, KEY_READ | KEY_WRITE)
        .map_err(|e| anyhow::anyhow!(
            "opening HKCU\\{} to clear backup: {}",
            STARTUP_KEY_PATH,
            e
        ))?;

    let old_console = read_optional_registry_string(&startup, WEZTERM_LAST_CONSOLE)?;
    let old_terminal = read_optional_registry_string(&startup, WEZTERM_LAST_TERMINAL)?;
    match (&old_console, &old_terminal) {
        (None, None) => return Ok(()),
        (Some(_), Some(_)) => {}
        _ => {
            return Err(anyhow::anyhow!(
                "backup values became partial before cleanup; preserving the remaining value"
            ));
        }
    }

    startup
        .delete_value(WEZTERM_LAST_CONSOLE)
        .map_err(|e| anyhow::anyhow!("deleting console backup: {}", e))?;

    if let Err(delete_error) = startup.delete_value(WEZTERM_LAST_TERMINAL) {
        let rollback = restore_registry_string(&startup, WEZTERM_LAST_CONSOLE, &old_console);
        return match rollback {
            Ok(()) => Err(anyhow::anyhow!(
                "deleting terminal backup failed; console backup was restored: {}",
                delete_error
            )),
            Err(rollback_error) => Err(anyhow::anyhow!(
                "deleting terminal backup failed ({}) and console-backup rollback failed ({}); manual recovery may be required",
                delete_error,
                rollback_error
            )),
        };
    }
    Ok(())
}

/// Read a CLSID's `LocalServer32` registry value (the exe path for a
/// COM class) from a registry root (HKCU or HKLM), extract just the exe
/// path (stripping quotes and arguments), and return it as a `PathBuf`.
/// Returns `None` if missing or empty.
pub fn read_local_server_exe(root: &RegKey, clsid: &str) -> Option<PathBuf> {
    let path = format!("{}\\LocalServer32", clsid_registry_path(clsid));
    let key = root.open_subkey_with_flags(&path, KEY_READ).ok()?;
    let value: String = key.get_value("").ok()?;
    let exe = extract_exe_token(&value);
    if exe.is_empty() {
        None
    } else {
        Some(PathBuf::from(exe))
    }
}

/// Extract the exe path token from a `LocalServer32` value:
/// `"C:\path\with spaces.exe" --args`, `C:\path\no-spaces.exe`, or
/// `C:\path\no-spaces.exe --args`.
pub fn extract_exe_token(value: &str) -> &str {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return &rest[..end];
        }
    }
    trimmed.split_whitespace().next().unwrap_or("")
}

#[cfg(test)]
pub fn parse_guid(s: &str) -> Option<GUID> {
    let s = s.trim();
    let s = s.trim_start_matches('{').trim_end_matches('}');
    let parts: Vec<&str> = s.splitn(5, '-').collect();
    if parts.len() != 5 {
        return None;
    }
    let data1 = u32::from_str_radix(parts[0], 16).ok()?;
    let data2 = u16::from_str_radix(parts[1], 16).ok()?;
    let data3 = u16::from_str_radix(parts[2], 16).ok()?;
    if parts[3].len() != 4 || parts[4].len() != 12 {
        return None;
    }
    let mut data4 = [0u8; 8];
    for (i, byte_str) in parts[3]
        .as_bytes()
        .chunks(2)
        .chain(parts[4].as_bytes().chunks(2))
        .enumerate()
    {
        let hex = std::str::from_utf8(byte_str).ok()?;
        data4[i] = u8::from_str_radix(hex, 16).ok()?;
    }
    Some(GUID {
        Data1: data1,
        Data2: data2,
        Data3: data3,
        Data4: data4,
    })
}

#[cfg(test)]
pub(crate) static BACKUP_TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wezterm_guid() {
        let g = parse_guid(WEZTERM_TERMHOST_TERMINAL_CLSID).expect("parse wezterm guid");
        let s = guid_to_string(&g);
        assert_eq!(
            s.to_uppercase(),
            WEZTERM_TERMHOST_TERMINAL_CLSID.to_uppercase()
        );
    }

    #[test]
    fn parse_microsoft_terminal_guid() {
        let g = parse_guid("{E12CFF52-A866-4C77-9A90-F570A7AA2C6B}").expect("parse ms guid");
        assert_eq!(g.Data1, 0xE12CFF52);
    }

    #[test]
    fn parse_rejects_malformed() {
        assert!(parse_guid("not a guid").is_none());
        assert!(parse_guid("{too-short}").is_none());
        assert!(parse_guid("{XXXXXXXX-0000-0000-0000-000000000000}").is_none());
    }

    #[test]
    fn roundtrip_all_known_clsids() {
        for s in [
            WEZTERM_TERMHOST_TERMINAL_CLSID,
            WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID,
            TERMHOST_LET_WINDOWS_DECIDE,
        ] {
            let g = parse_guid(s).unwrap_or_else(|| panic!("parse {}", s));
            let back = guid_to_string(&g);
            assert_eq!(back.to_uppercase(), s.to_uppercase(), "roundtrip {}", s);
        }
    }

    #[test]
    fn const_guids_match_strings() {
        let wez = parse_guid(WEZTERM_TERMHOST_TERMINAL_CLSID).unwrap();
        assert!(wez.Data1 == CLSID_WezTermTerminalHandoff.Data1);
        assert!(wez.Data2 == CLSID_WezTermTerminalHandoff.Data2);
        assert!(wez.Data3 == CLSID_WezTermTerminalHandoff.Data3);
        assert!(wez.Data4 == CLSID_WezTermTerminalHandoff.Data4);
    }
}
