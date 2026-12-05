pub struct EnableCommand {}

impl EnableCommand {
    pub fn run() -> anyhow::Result<()> {
        // Fail before touching the Registry if the runtime payload is incomplete.
        // Enabling without these binaries can make delegated consoles fail to
        // start (STATUS_DLL_INIT_FAILED / 0xc0000142).
        let openconsole = crate::resolve_bundled_openconsole_path()
            .filter(|path| path.is_file())
            .ok_or_else(|| anyhow::anyhow!(
                "bundled OpenConsole.exe is missing; reinstall or rebuild the complete Windows package"
            ))?;
        let proxy_stub = crate::resolve_proxy_stub_dll_path()
            .filter(|path| path.is_file())
            .ok_or_else(|| anyhow::anyhow!(
                "OpenConsoleProxy.dll is missing; refusing to enable without the COM proxy/stub runtime"
            ))?;

        // Capture the previous values before writing any COM or delegation data.
        // Partial pre-existing Delegation state is an error, not an empty default.
        crate::registration::capture_delegation_backup()?;

        register_local_server_for_unpackaged()?;
        crate::register_openconsole_fallback()
            .map_err(|e| anyhow::anyhow!("registering bundled OpenConsole fallback: {e:#}"))?;
        crate::register_proxy_stub_per_user(&proxy_stub)
            .map_err(|e| anyhow::anyhow!("registering OpenConsole proxy/stub: {e:#}"))?;
        crate::register_termhost()?;

        println!(
            "WezTerm is now the Windows default terminal.\n\
             \n\
             Terminal CLSID : {}\n\
             Console CLSID  : {} (bundled OpenConsole fallback)\n\
             OpenConsole    : {}\n\
             Proxy/stub     : {}\n\
             Registry key   : HKCU\\Console\\%%Startup\\DelegationConsole, DelegationTerminal",
            crate::WEZTERM_TERMHOST_TERMINAL_CLSID,
            crate::WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID,
            openconsole.display(),
            proxy_stub.display()
        );
        println!(
            "\nRegistered HKCU\\Software\\Classes\\CLSID\\{}\\LocalServer32 -> wezterm-gui.exe.",
            crate::WEZTERM_TERMHOST_TERMINAL_CLSID
        );
        Ok(())
    }
}

fn register_local_server_for_unpackaged() -> anyhow::Result<()> {
    let exe_path = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("determining wezterm-gui.exe path: {}", e))?;

    let clsid = crate::WEZTERM_TERMHOST_TERMINAL_CLSID;
    register_local_server_for_clsid(clsid, &exe_path)
}

fn register_local_server_for_clsid(clsid: &str, exe_path: &std::path::Path) -> anyhow::Result<()> {
    use winreg::enums::*;
    use winreg::RegKey;

    let exe_str = exe_path.to_string_lossy();
    let key_path = crate::registration::clsid_registry_path(clsid);

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, disposition) = hkcu
        .create_subkey(&key_path)
        .map_err(|e| anyhow::anyhow!("creating HKCU\\{}: {}", key_path, e))?;

    // This CLSID is reserved for WezTerm. Never claim an existing key merely
    // because its server path is missing or stale; it may belong to another app.
    if disposition != REG_CREATED_NEW_KEY && !crate::key_is_wezterm_owned(&key) {
        let existing = crate::registration::read_local_server_exe(&hkcu, clsid)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<missing or unreadable LocalServer32>".to_string());
        return Err(anyhow::anyhow!(
            "CLSID {} already exists in HKCU and is not marked WezTerm-owned ({}); refusing to overwrite it",
            clsid,
            existing
        ));
    }

    // Mark only a new key or a positively identified WezTerm key.
    // If a later write fails, disable can still recognize the partial entry.
    key.set_value(crate::WEZTERM_OWNED_VALUE, &1u32)
        .map_err(|e| anyhow::anyhow!("writing WezTermOwned marker: {}", e))?;
    key.set_value("", &"WezTerm Default Terminal Handoff")
        .map_err(|e| anyhow::anyhow!("writing default value: {}", e))?;

    let (local_server, _) = key
        .create_subkey("LocalServer32")
        .map_err(|e| anyhow::anyhow!("creating LocalServer32: {}", e))?;
    let cmd_line = format!("\"{}\"", exe_str);
    local_server
        .set_value("", &cmd_line)
        .map_err(|e| anyhow::anyhow!("writing LocalServer32 value: {}", e))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_helpers::{
        cleanup_backup_values, StartupKeyGuard, TestClsid, DELEGATION_CONSOLE, DELEGATION_TERMINAL,
        LAST_TERMINAL, STARTUP_KEY,
    };
    use winreg::enums::*;
    use winreg::RegKey;

    /// Verify that capture_delegation_backup skips when WezTerm is already default
    /// (idempotency — doesn't overwrite the original pre-WezTerm capture).
    #[test]
    fn capture_skips_when_wezterm_already_default() {
        let _guard = crate::registration::BACKUP_TEST_GUARD
            .lock()
            .unwrap();
        let _startup_guard = StartupKeyGuard::capture();
        cleanup_backup_values();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (startup, _) = hkcu.create_subkey(STARTUP_KEY).unwrap();

        // Set Delegation* to WezTerm's CLSIDs (simulating already-default).
        // Both values must be set so current_registration() returns Some,
        // which is required for the idempotency guard to fire.
        startup
            .set_value(
                DELEGATION_CONSOLE,
                &crate::WEZTERM_TERMHOST_FALLBACK_CONSOLE_CLSID.to_string(),
            )
            .unwrap();
        startup
            .set_value(
                DELEGATION_TERMINAL,
                &crate::WEZTERM_TERMHOST_TERMINAL_CLSID.to_string(),
            )
            .unwrap();
        // Write a stale backup value that should NOT be overwritten
        startup
            .set_value(LAST_TERMINAL, &"{OLD-VALUE}".to_string())
            .unwrap();

        crate::registration::capture_delegation_backup().unwrap();

        // Re-open key — the function may have recreated it internally
        let startup = hkcu.open_subkey_with_flags(STARTUP_KEY, KEY_READ).unwrap();
        let last: String = startup.get_value(LAST_TERMINAL).unwrap();
        assert_eq!(last, "{OLD-VALUE}");
    }

    /// Verify that capture_delegation_backup writes when another host is default.
    #[test]
    fn capture_writes_when_other_default() {
        let _guard = crate::registration::BACKUP_TEST_GUARD
            .lock()
            .unwrap();
        let _startup_guard = StartupKeyGuard::capture();
        cleanup_backup_values();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (startup, _) = hkcu.create_subkey(STARTUP_KEY).unwrap();

        startup
            .set_value(DELEGATION_CONSOLE, &"{OTHER-CONSOLE}".to_string())
            .unwrap();
        startup
            .set_value(DELEGATION_TERMINAL, &"{OTHER-TERMINAL}".to_string())
            .unwrap();

        crate::registration::capture_delegation_backup().unwrap();

        let console: String = startup.get_value("WezTerm_Last_Console").unwrap();
        let terminal: String = startup.get_value(LAST_TERMINAL).unwrap();
        assert_eq!(console, "{OTHER-CONSOLE}");
        assert_eq!(terminal, "{OTHER-TERMINAL}");
    }

    /// Verify that capture_delegation_backup writes null GUID when no default exists.
    #[test]
    fn capture_writes_null_guid_when_no_default() {
        let _guard = crate::registration::BACKUP_TEST_GUARD
            .lock()
            .unwrap();
        let _startup_guard = StartupKeyGuard::capture();
        cleanup_backup_values();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (startup, _) = hkcu.create_subkey(STARTUP_KEY).unwrap();
        let _ = startup.delete_value(DELEGATION_CONSOLE);
        let _ = startup.delete_value(DELEGATION_TERMINAL);

        crate::registration::capture_delegation_backup().unwrap();

        // Re-open key — capture created it fresh after we deleted it
        let startup = hkcu.open_subkey_with_flags(STARTUP_KEY, KEY_READ).unwrap();
        let console: String = startup.get_value("WezTerm_Last_Console").unwrap();
        let terminal: String = startup.get_value(LAST_TERMINAL).unwrap();
        assert_eq!(console, "{00000000-0000-0000-0000-000000000000}");
        assert_eq!(terminal, "{00000000-0000-0000-0000-000000000000}");
    }

    /// Verify that local-server registration creates the expected registry
    /// entries with WezTerm ownership marker.
    #[test]
    fn enable_registers_local_server() {
        let test_key = TestClsid::new();
        let exe_path = std::env::current_exe().unwrap();
        register_local_server_for_clsid(&test_key.clsid, &exe_path).unwrap();

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key_path = test_key.key_path();
        let key = hkcu.open_subkey_with_flags(&key_path, KEY_READ).unwrap();

        let name: String = key.get_value("").unwrap();
        assert!(name.contains("WezTerm"));

        let owned: u32 = key.get_value(crate::WEZTERM_OWNED_VALUE).unwrap();
        assert_eq!(owned, 1u32);

        let local_server = key.open_subkey("LocalServer32").unwrap();
        let exe: String = local_server.get_value("").unwrap();
        assert_eq!(exe, format!("\"{}\"", exe_path.to_string_lossy()));
    }

    #[test]
    fn capture_rejects_partial_delegation_and_preserves_existing_backup() {
        let _guard = crate::registration::BACKUP_TEST_GUARD
            .lock()
            .unwrap();
        let _startup_guard = StartupKeyGuard::capture();
        cleanup_backup_values();

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (startup, _) = hkcu.create_subkey(STARTUP_KEY).unwrap();
        startup
            .set_value(DELEGATION_CONSOLE, &"{OTHER-CONSOLE}".to_string())
            .unwrap();
        let _ = startup.delete_value(DELEGATION_TERMINAL);
        startup
            .set_value(LAST_TERMINAL, &"{KEEP-THIS-BACKUP}".to_string())
            .unwrap();

        let error = crate::registration::capture_delegation_backup()
            .expect_err("a partial Delegation registration must fail closed");
        assert!(error.to_string().contains("only one of"));

        let startup = hkcu.open_subkey_with_flags(STARTUP_KEY, KEY_READ).unwrap();
        let console: String = startup.get_value(DELEGATION_CONSOLE).unwrap();
        let terminal: std::io::Result<String> = startup.get_value(DELEGATION_TERMINAL);
        let backup: String = startup.get_value(LAST_TERMINAL).unwrap();
        assert_eq!(console, "{OTHER-CONSOLE}");
        assert!(terminal.is_err());
        assert_eq!(backup, "{KEEP-THIS-BACKUP}");
    }

    #[test]
    fn enable_does_not_overwrite_foreign_clsid_with_stale_server_path() {
        let test_key = TestClsid::new();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey(test_key.key_path()).unwrap();
        let (local_server, _) = key.create_subkey("LocalServer32").unwrap();
        local_server
            .set_value("", &"C:\\\\missing\\\\foreign-terminal.exe".to_string())
            .unwrap();

        let error = register_local_server_for_clsid(
            &test_key.clsid,
            std::path::Path::new("C:\\\\wezterm\\\\wezterm-gui.exe"),
        )
        .expect_err("an unowned CLSID must not be replaced even when its path is stale");
        assert!(error.to_string().contains("not marked WezTerm-owned"));

        let key = hkcu
            .open_subkey_with_flags(test_key.key_path(), KEY_READ)
            .unwrap();
        let owned: std::io::Result<u32> = key.get_value(crate::WEZTERM_OWNED_VALUE);
        assert!(owned.is_err());
        let local_server = key.open_subkey("LocalServer32").unwrap();
        let value: String = local_server.get_value("").unwrap();
        assert_eq!(value, "C:\\\\missing\\\\foreign-terminal.exe");
    }

}
