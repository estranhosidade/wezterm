//! Register the proxy/stub DLL (OpenConsoleProxy.dll) for cross-process
//! COM marshalling. A proxy stub serializes COM interface calls across
//! process boundaries — the handoff interfaces need this because the
//! terminal host and conhost run in separate processes.

use std::path::{Path, PathBuf};
use winreg::enums::*;
use winreg::RegKey;

use super::{clsid_registry_path, key_is_wezterm_owned, WEZTERM_OWNED_VALUE};

// This CLSID must match the PROXY_CLSID_IS baked into OpenConsoleProxy.dll
// at compile time (microsoft/terminal Host.Proxy.vcxproj).
pub const WEZTERM_PROXY_STUB_CLSID: &str = "{3171DE52-6EFA-4AEF-8A9F-D02BD67E7A4F}";

/// Interface IIDs that need proxy/stub marshalling.
pub const TERMHOST_HANDOFF_IIDS: &[&str] = &[
    "{E686C757-9A35-4A1C-B3CE-0BCC8B5C69F4}",
    "{6F23DA90-15C5-4203-9DB0-64E73F1B1B00}",
    "{746E6BC0-AB05-4E38-AB14-71E86763141F}",
];

pub fn resolve_proxy_stub_dll_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let candidate = exe_dir.join("OpenConsoleProxy.dll");
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

/// Read an optional registry subkey, preserving access and I/O errors.
fn open_optional_subkey(root: &RegKey, path: &str) -> anyhow::Result<Option<RegKey>> {
    match root.open_subkey_with_flags(path, KEY_READ) {
        Ok(key) => Ok(Some(key)),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("opening registry key {}: {}", path, e)),
    }
}

/// Register the proxy/stub DLL in HKCU (per-user only).
///
/// The proxy CLSID is checked before any interface mapping is changed. A
/// foreign or machine-wide registration is never shadowed, and conflicting
/// per-IID ProxyStubClsid32 values are never overwritten.
pub fn register_proxy_stub_per_user(dll_path: &Path) -> anyhow::Result<()> {
    if !dll_path.is_file() {
        anyhow::bail!(
            "OpenConsoleProxy.dll is missing or is not a file: {}",
            dll_path.display()
        );
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let dll_str = dll_path.to_string_lossy().to_string();
    let clsid_path = clsid_registry_path(WEZTERM_PROXY_STUB_CLSID);
    let inproc_path = format!("{}\\InProcServer32", clsid_path);

    // Preflight all interface mappings before changing the registry. An
    // existing mapping to a different CLSID may belong to another proxy.
    for iid in TERMHOST_HANDOFF_IIDS {
        let ps_path = format!("Software\\Classes\\Interface\\{}\\ProxyStubClsid32", iid);
        if let Some(ps) = open_optional_subkey(&hkcu, &ps_path)? {
            let existing = ps
                .get_value::<String, _>("")
                .unwrap_or_default()
                .trim()
                .to_string();
            if !existing.is_empty()
                && !existing.eq_ignore_ascii_case(WEZTERM_PROXY_STUB_CLSID)
            {
                anyhow::bail!(
                    "Interface\\{} already maps to proxy CLSID {}; refusing to overwrite it",
                    iid,
                    existing
                );
            }
            if existing.is_empty() && !key_is_wezterm_owned(&ps) {
                anyhow::bail!(
                    "Interface\\{} has an existing unowned empty ProxyStubClsid32 key; refusing to claim it",
                    iid
                );
            }
        }
    }

    // Do not shadow an existing foreign HKCU or machine-wide class. A
    // marked InProcServer32 child is accepted as an interrupted older
    // WezTerm installation and can be completed safely.
    let existing_clsid = open_optional_subkey(&hkcu, &clsid_path)?;
    let class_is_new = existing_clsid.is_none();
    let parent_was_owned = existing_clsid
        .as_ref()
        .map(key_is_wezterm_owned)
        .unwrap_or(false);
    let inproc_was_owned = if existing_clsid.is_some() {
        open_optional_subkey(&hkcu, &inproc_path)?
            .as_ref()
            .map(key_is_wezterm_owned)
            .unwrap_or(false)
    } else {
        false
    };

    if existing_clsid.is_some() && !parent_was_owned && !inproc_was_owned {
        let path = open_optional_subkey(&hkcu, &inproc_path)?
            .and_then(|key| key.get_value::<String, _>("").ok())
            .unwrap_or_else(|| "<missing or unreadable InProcServer32>".to_string());
        anyhow::bail!(
            "proxy CLSID {} already has a non-WezTerm HKCU registration ({}); refusing to overwrite it",
            WEZTERM_PROXY_STUB_CLSID,
            path
        );
    }

    if existing_clsid.is_none() && open_optional_subkey(&hklm, &clsid_path)?.is_some() {
        let machine_server = open_optional_subkey(&hklm, &inproc_path)?
            .and_then(|key| key.get_value::<String, _>("").ok())
            .unwrap_or_else(|| "<missing or unreadable InProcServer32>".to_string());
        anyhow::bail!(
            "proxy CLSID {} is registered machine-wide ({}); refusing to shadow it with HKCU",
            WEZTERM_PROXY_STUB_CLSID,
            machine_server
        );
    }

    let clsid_key = match existing_clsid {
        Some(_) => hkcu
            .open_subkey_with_flags(&clsid_path, KEY_READ | KEY_WRITE)
            .map_err(|e| anyhow::anyhow!("opening HKCU\\{} for update: {}", clsid_path, e))?,
        None => hkcu
            .create_subkey(&clsid_path)
            .map(|(key, _)| key)
            .map_err(|e| anyhow::anyhow!("creating HKCU\\{}: {}", clsid_path, e))?,
    };

    // Mark only a newly-created class root or one already positively
    // identified as WezTerm-owned. An interrupted old install may have
    // marked only InProcServer32; in that case leave the parent metadata
    // untouched and modify only the owned child.
    if class_is_new {
        clsid_key
            .set_value(WEZTERM_OWNED_VALUE, &1u32)
            .map_err(|e| anyhow::anyhow!("writing proxy CLSID ownership marker: {}", e))?;
        clsid_key
            .set_value("", &"WezTerm TermHost Proxy Stub")
            .map_err(|e| anyhow::anyhow!("writing proxy CLSID default value: {}", e))?;
    } else if parent_was_owned {
        clsid_key
            .set_value("", &"WezTerm TermHost Proxy Stub")
            .map_err(|e| anyhow::anyhow!("writing proxy CLSID default value: {}", e))?;
    }

    let (inproc, _) = clsid_key
        .create_subkey("InProcServer32")
        .map_err(|e| anyhow::anyhow!("creating InProcServer32: {}", e))?;
    inproc
        .set_value("", &dll_str)
        .map_err(|e| anyhow::anyhow!("writing InProcServer32 value: {}", e))?;
    inproc
        .set_value("ThreadingModel", &"Both")
        .map_err(|e| anyhow::anyhow!("writing ThreadingModel: {}", e))?;
    inproc
        .set_value(WEZTERM_OWNED_VALUE, &1u32)
        .map_err(|e| anyhow::anyhow!("writing InProcServer32 ownership marker: {}", e))?;

    // Only after the proxy class is valid do we publish the interface maps.
    for iid in TERMHOST_HANDOFF_IIDS {
        let iid_path = format!("Software\\Classes\\Interface\\{}", iid);
        let (interface_key, disposition) = hkcu
            .create_subkey(&iid_path)
            .map_err(|e| anyhow::anyhow!("creating HKCU\\{}: {}", iid_path, e))?;
        if disposition == REG_CREATED_NEW_KEY {
            interface_key
                .set_value("", &"WezTerm TermHost Handoff Interface")
                .map_err(|e| anyhow::anyhow!("writing Interface default value: {}", e))?;
            interface_key
                .set_value(WEZTERM_OWNED_VALUE, &1u32)
                .map_err(|e| anyhow::anyhow!("writing Interface ownership marker: {}", e))?;
        }

        let (proxy_mapping, disposition) = interface_key
            .create_subkey("ProxyStubClsid32")
            .map_err(|e| anyhow::anyhow!("creating ProxyStubClsid32: {}", e))?;
        if disposition != REG_CREATED_NEW_KEY && !key_is_wezterm_owned(&proxy_mapping) {
            let existing = proxy_mapping
                .get_value::<String, _>("")
                .unwrap_or_default();
            if !existing.eq_ignore_ascii_case(WEZTERM_PROXY_STUB_CLSID) {
                anyhow::bail!(
                    "Interface\\{} ProxyStubClsid32 changed during registration; refusing to overwrite {}",
                    iid,
                    existing
                );
            }
            // The same CLSID was already registered by another component.
            // Do not claim or delete that component's interface mapping.
            continue;
        }

        proxy_mapping
            .set_value("", &WEZTERM_PROXY_STUB_CLSID)
            .map_err(|e| anyhow::anyhow!("writing ProxyStubClsid32 value: {}", e))?;
        proxy_mapping
            .set_value(WEZTERM_OWNED_VALUE, &1u32)
            .map_err(|e| anyhow::anyhow!("writing ProxyStubClsid32 ownership marker: {}", e))?;
        log::info!(
            "Registered Interface\\{} -> {}",
            iid,
            WEZTERM_PROXY_STUB_CLSID
        );
    }

    log::info!(
        "Registered CLSID\\{}\\InProcServer32 -> {} (ThreadingModel=Both)",
        WEZTERM_PROXY_STUB_CLSID,
        dll_str
    );
    Ok(())
}
