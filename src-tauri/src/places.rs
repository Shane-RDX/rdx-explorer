//! Cloud and app folders that File Explorer shows at the top of its sidebar:
//! Autodesk Desktop Connector (Fusion, Docs), OneDrive, Dropbox, Box, iCloud and anything else
//! that registers itself the same way. Each is a real folder on disk underneath, so RDX can
//! browse it like any other once we know the path.
//!
//! Sources, merged and de-duplicated by path:
//! - HKCU / HKLM ...\Explorer\Desktop\NameSpace → CLSID → Instance\InitPropertyBag\TargetFolderPath
//! - OneDrive accounts (HKCU\Software\Microsoft\OneDrive\Accounts\*\UserFolder), whose sidebar
//!   entry often points at a known-folder id instead of a path.

use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;
use winreg::enums::*;
use winreg::RegKey;

#[derive(Serialize)]
pub struct Place {
    name: String,
    path: String,
    /// "onedrive" | "autodesk" | "cloud" — picks the sidebar icon.
    kind: String,
}

const NAMESPACE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";

fn kind_for(name: &str, path: &str) -> &'static str {
    let s = format!("{name} {path}").to_lowercase();
    if s.contains("onedrive") {
        "onedrive"
    } else if s.contains("autodesk") || s.contains(r"\dc\") || s.contains("fusion") {
        "autodesk"
    } else {
        "cloud"
    }
}

fn clsid_name_and_path(clsid: &str) -> Option<(String, String)> {
    let roots = [
        RegKey::predef(HKEY_CURRENT_USER).open_subkey(format!(r"Software\Classes\CLSID\{clsid}")),
        RegKey::predef(HKEY_CLASSES_ROOT).open_subkey(format!(r"CLSID\{clsid}")),
    ];
    for k in roots.into_iter().flatten() {
        let name: String = k.get_value("").unwrap_or_default();
        let path: Option<String> = k
            .open_subkey(r"Instance\InitPropertyBag")
            .ok()
            .and_then(|b| b.get_value("TargetFolderPath").ok());
        if let Some(p) = path.filter(|p| !p.is_empty()) {
            let p = expand_env(&p);
            let name = if name.is_empty() {
                Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            } else {
                name
            };
            return Some((name, p));
        }
    }
    None
}

/// %USERPROFILE%\x → C:\Users\me\x
fn expand_env(s: &str) -> String {
    let mut out = s.to_string();
    while let Some(a) = out.find('%') {
        let Some(len) = out[a + 1..].find('%') else { break };
        let var = &out[a + 1..a + 1 + len];
        match std::env::var(var) {
            Ok(v) => out.replace_range(a..a + len + 2, &v),
            Err(_) => break,
        }
    }
    out
}

#[tauri::command]
pub async fn cloud_places() -> Vec<Place> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |name: String, path: String, out: &mut Vec<Place>| {
        let key = path.to_lowercase().trim_end_matches('\\').to_string();
        if name.is_empty() || !Path::new(&path).is_dir() || !seen.insert(key) {
            return;
        }
        let kind = kind_for(&name, &path).to_string();
        out.push(Place { name, path, kind });
    };

    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Ok(ns) = RegKey::predef(hive).open_subkey(NAMESPACE) {
            for clsid in ns.enum_keys().flatten() {
                if let Some((name, path)) = clsid_name_and_path(&clsid) {
                    push(name, path, &mut out);
                }
            }
        }
    }

    if let Ok(accts) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Microsoft\OneDrive\Accounts") {
        for id in accts.enum_keys().flatten() {
            let Ok(a) = accts.open_subkey(&id) else { continue };
            let Ok(folder) = a.get_value::<String, _>("UserFolder") else { continue };
            let label: String = a.get_value("DisplayName").unwrap_or_default();
            let name = if id.eq_ignore_ascii_case("Personal") || label.is_empty() {
                "OneDrive - Personal".to_string()
            } else {
                format!("OneDrive - {label}")
            };
            push(name, folder, &mut out);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn lists_places_on_this_pc() {
        let list = tauri::async_runtime::block_on(super::cloud_places());
        for p in &list { println!("PLACE {} | {} | {}", p.kind, p.name, p.path); }
        assert!(list.iter().all(|p| std::path::Path::new(&p.path).is_dir()));
    }
}
