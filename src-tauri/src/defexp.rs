//! "Replace File Explorer": makes RDX Explorer the handler for folders, drives and (optionally) Win+E.
//! Everything lives under HKEY_CURRENT_USER\Software\Classes (per-user, no admin, fully reversible).
//!
//! Two independent pieces:
//! - Folders: Directory\shell and Drive\shell get an "rdxexplorer" verb set as the default, so
//!   double-clicking a folder or drive anywhere opens it here.
//! - Win+E (opt-in, needs Folders on): the "This PC" CLSID's opennewwindow verb is what Win+E runs.
//!   It does the most damage when broken (it also hits File Explorer's own windows), hence opt-in.
//!
//! RULE: Windows must never be left pointing at an exe that doesn't exist.
//! - Only an installed copy may take over (a portable exe can be moved or deleted).
//! - Every start heals a registration that points at a missing exe.
//! - `rdx-explorer.exe --unregister-default` undoes everything without a window (used by the uninstaller).
//! - tools/restore-file-explorer.reg undoes it with no app at all.
//!
//! Turning a piece off restores whatever default another program had before (e.g. OneCommander).
//! explorer.exe itself is never touched, so "Show in File Explorer" keeps working either way.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winreg::enums::*;
use winreg::RegKey;

const VERB: &str = "rdxexplorer";
const WIN_E: &str = r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";
const WIN_E_CMD: &str = r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command";
const SAVE: &str = r"Software\RDX Explorer";
const MARK: &str = "rdx-explorer";

/// A one-time message from the startup repair, picked up by the UI with the first status call.
static NOTICE: Mutex<Option<String>> = Mutex::new(None);

fn hkcu() -> RegKey {
    RegKey::predef(HKEY_CURRENT_USER)
}

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

fn lower(p: &Path) -> String {
    p.to_string_lossy().to_lowercase().trim_end_matches('\\').to_string()
}

fn under(path: &Path, dir: &Path) -> bool {
    let (p, d) = (lower(path), lower(dir));
    !d.is_empty() && p.starts_with(&format!("{d}\\"))
}

/// Folders that a cloud client syncs (OneDrive, including Files On-Demand).
fn cloud_folders() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(PathBuf::from))
        .collect();
    if let Ok(accounts) = hkcu().open_subkey(r"Software\Microsoft\OneDrive\Accounts") {
        for name in accounts.enum_keys().flatten() {
            if let Ok(folder) = accounts.open_subkey(&name).and_then(|k| k.get_value::<String, _>("UserFolder")) {
                if !folder.is_empty() {
                    out.push(PathBuf::from(folder));
                }
            }
        }
    }
    out
}

/// Ok if this exe is an installed copy that can safely own the takeover; otherwise the reason it can't.
fn check_installed(path: &Path) -> Result<(), String> {
    const MSG: &str = "Install RDX Explorer to use this. A portable copy can be moved or deleted, which would break folder opening in Windows.";
    if cloud_folders().iter().any(|c| under(path, c)) {
        return Err(MSG.into());
    }
    let homes: Vec<PathBuf> = ["LOCALAPPDATA", "ProgramFiles"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(|b| PathBuf::from(b).join("RDX Explorer")))
        .collect();
    if homes.iter().any(|h| under(path, h)) {
        Ok(())
    } else {
        Err(MSG.into())
    }
}

/// `"C:\x\rdx-explorer.exe" "%V"` → `C:\x\rdx-explorer.exe`
fn exe_from_cmd(cmd: &str) -> PathBuf {
    let c = cmd.trim();
    let p = if let Some(rest) = c.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else {
        c.split(".exe").next().map(|s| s.trim_end()).unwrap_or(c)
    };
    let mut s = p.to_string();
    if !c.starts_with('"') && !s.to_lowercase().ends_with(".exe") {
        s.push_str(".exe");
    }
    PathBuf::from(s)
}

fn is_ours(cmd: &str) -> bool {
    cmd.to_lowercase().contains(MARK)
}

fn verb_cmd(class: &str) -> Option<String> {
    hkcu()
        .open_subkey(format!(r"Software\Classes\{class}\shell\{VERB}\command"))
        .ok()
        .and_then(|k| k.get_value("").ok())
}

fn verb_is_default(class: &str) -> bool {
    hkcu()
        .open_subkey(format!(r"Software\Classes\{class}\shell"))
        .ok()
        .and_then(|k| k.get_value::<String, _>("").ok())
        .as_deref()
        == Some(VERB)
}

fn win_e_cmd() -> Option<String> {
    hkcu().open_subkey(WIN_E_CMD).ok().and_then(|k| k.get_value("").ok())
}

/// "C:\Program Files\X\Thing.exe" -a  →  "Thing"
fn program_name(cmd: &str) -> String {
    let p = exe_from_cmd(cmd);
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn folders_on() -> bool {
    verb_is_default("Directory") && verb_cmd("Directory").is_some()
}
fn win_e_on() -> bool {
    win_e_cmd().map(|c| is_ours(&c)).unwrap_or(false) || crate::wine::run_cmd().is_some()
}

/// Every exe path Windows currently has registered for us.
fn registered_cmds() -> Vec<String> {
    let mut v = Vec::new();
    for c in ["Directory", "Drive"] {
        if let Some(cmd) = verb_cmd(c) {
            v.push(cmd);
        }
    }
    if let Some(cmd) = win_e_cmd().filter(|c| is_ours(c)) {
        v.push(cmd);
    }
    if let Some(cmd) = crate::wine::run_cmd() {
        v.push(cmd);
    }
    v
}

#[derive(serde::Serialize)]
pub struct Status {
    /// Folders and drives open here.
    folders: bool,
    /// Win+E opens here.
    win_e: bool,
    /// The exe Windows will run for us (first registered command), if any.
    registered: Option<String>,
    /// That exe exists.
    registered_ok: bool,
    /// Registered, but pointing at a different (existing) copy of RDX Explorer.
    stale: bool,
    /// Another program that currently owns Win+E (e.g. "OneCommander"), if any.
    other: Option<String>,
    /// Why this copy can't take over (portable / cloud-synced), if it can't.
    blocked: Option<String>,
    /// One-time message from the startup repair.
    notice: Option<String>,
    exe: String,
    /// An installed copy (not this one) that can do the takeover, if there is one.
    installed: Option<String>,
}

/// The installed copy of RDX Explorer, if any (per-user install first).
pub(crate) fn installed_copy() -> Option<PathBuf> {
    ["LOCALAPPDATA", "ProgramFiles"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(|b| PathBuf::from(b).join("RDX Explorer").join("rdx-explorer.exe")))
        .find(|p| p.is_file())
}

#[tauri::command]
pub fn default_explorer_status() -> Result<Status, String> {
    let me = exe()?;
    let cmds = registered_cmds();
    let registered = cmds.first().map(|c| exe_from_cmd(c));
    let registered_ok = registered.as_ref().map(|p| p.is_file()).unwrap_or(true);
    let stale = registered.as_ref().map(|p| lower(p) != lower(&me)).unwrap_or(false);
    let other = win_e_cmd().filter(|c| !is_ours(c)).map(|c| program_name(&c)).filter(|n| !n.is_empty());
    Ok(Status {
        folders: folders_on(),
        win_e: win_e_on(),
        registered: registered.map(|p| p.to_string_lossy().into_owned()),
        registered_ok,
        stale,
        other,
        blocked: check_installed(&me).err(),
        notice: NOTICE.lock().unwrap().take(),
        installed: installed_copy().filter(|p| lower(p) != lower(&me)).map(|p| p.to_string_lossy().into_owned()),
        exe: me.to_string_lossy().into_owned(),
    })
}

fn save_key() -> std::io::Result<RegKey> {
    hkcu().create_subkey(SAVE).map(|(k, _)| k)
}

/// Take a saved value and delete it.
fn take_saved(name: &str) -> Option<String> {
    let s = hkcu().open_subkey_with_flags(SAVE, KEY_ALL_ACCESS).ok()?;
    let v = s.get_value(name).ok();
    let _ = s.delete_value(name);
    v
}

/// Remove HKCU\Software\RDX Explorer once nothing is saved in it.
fn tidy_save_key() {
    if let Ok(s) = hkcu().open_subkey(SAVE) {
        if s.enum_values().next().is_none() && s.enum_keys().next().is_none() {
            drop(s);
            let _ = hkcu().delete_subkey(SAVE);
        }
    }
}

fn set_verb(class: &str, arg: &str, me: &str) -> std::io::Result<()> {
    let (shell, _) = hkcu().create_subkey(format!(r"Software\Classes\{class}\shell"))?;
    // Remember a default verb someone else set, so turning off puts it back.
    if let Ok(prev) = shell.get_value::<String, _>("") {
        if prev != VERB && !prev.is_empty() {
            save_key()?.set_value(format!("prev_{class}"), &prev)?;
        }
    }
    let (verb, _) = shell.create_subkey(VERB)?;
    verb.set_value("", &"Open in RDX Explorer")?;
    verb.set_value("Icon", &format!("\"{me}\",0"))?;
    let (cmd, _) = verb.create_subkey("command")?;
    cmd.set_value("", &format!("\"{me}\" \"{arg}\""))?;
    // Default verb last: Windows never sees it pointing at a verb without a command.
    shell.set_value("", &VERB)?;
    Ok(())
}

fn clear_verb(class: &str) -> std::io::Result<()> {
    let path = format!(r"Software\Classes\{class}\shell");
    let prev = take_saved(&format!("prev_{class}"));
    let Ok(shell) = hkcu().open_subkey_with_flags(&path, KEY_ALL_ACCESS) else { return Ok(()) };
    let is_ours = shell.get_value::<String, _>("").ok().as_deref() == Some(VERB);
    // Point the default away from our verb first, then delete the verb.
    match prev {
        Some(p) if is_ours => shell.set_value("", &p)?,
        None if is_ours => {
            let _ = shell.delete_value("");
        }
        _ => {}
    }
    let _ = shell.delete_subkey_all(VERB);
    Ok(())
}

fn set_win_e_key(me: &str) -> std::io::Result<()> {
    // Remember another program's Win+E (e.g. OneCommander) so turning off hands it back.
    if let Some(prev) = win_e_cmd() {
        if !is_ours(&prev) {
            save_key()?.set_value("prev_WinE", &prev)?;
        }
    }
    let (k, _) = hkcu().create_subkey(WIN_E_CMD)?;
    k.set_value("", &format!("\"{me}\""))?;
    // An empty DelegateExecute makes Windows run our command instead of the built-in handler.
    k.set_value("DelegateExecute", &"")?;
    // Newer Windows 11 builds ignore the key above, so also catch the keys themselves.
    crate::wine::enable(me)?;
    Ok(())
}

fn clear_win_e_key() -> std::io::Result<()> {
    crate::wine::disable();
    match take_saved("prev_WinE") {
        // Give Win+E back to whoever had it.
        Some(p) => {
            if win_e_on() || win_e_cmd().is_none() {
                let (k, _) = hkcu().create_subkey(WIN_E_CMD)?;
                k.set_value("", &p)?;
                k.set_value("DelegateExecute", &"")?;
            }
        }
        // Nobody did: removing our key brings back the normal File Explorer.
        None => {
            if win_e_on() {
                let _ = hkcu().delete_subkey_all(WIN_E);
            }
        }
    }
    Ok(())
}

/// Undo everything. Used by the "off" switch, `--unregister-default`, the uninstaller and the startup repair.
pub fn unregister_all() -> Result<(), String> {
    (|| -> std::io::Result<()> {
        clear_win_e_key()?;
        clear_verb("Directory")?;
        clear_verb("Drive")?;
        Ok(())
    })()
    .map_err(|e| e.to_string())?;
    tidy_save_key();
    Ok(())
}

/// Saved by `--prepare-update`: which pieces were on ("folders", "win_e"), comma separated.
const UPDATE: &str = "update_restore";

/// An update is in progress (the installer saved the switches and will put them back).
pub fn updating() -> bool {
    hkcu().open_subkey(SAVE).ok().and_then(|k| k.get_value::<String, _>(UPDATE).ok()).is_some()
}

/// Installer, before anything is replaced: remember the switches and stop the Win+E agent so
/// the exe isn't in use. Leaves folders and drives registered (they only point at a path).
/// Safe to run twice: a second call keeps what the first one saved.
pub fn prepare_update() {
    if !updating() {
        let mut on = Vec::new();
        if folders_on() {
            on.push("folders");
        }
        if win_e_on() {
            on.push("win_e");
        }
        if !on.is_empty() {
            if let Ok(k) = save_key() {
                let _ = k.set_value(UPDATE, &on.join(","));
            }
        }
    }
    crate::wine::disable_and_wait();
    crate::wine::close_other_copies();
}

/// Installer, after the new files are in place (or when it's cancelled): turn back on whatever
/// `prepare_update` saved, pointing at `target` (the installed exe), and restart the agent.
pub fn finish_update(target: &str) -> Result<(), String> {
    let Some(saved) = take_saved(UPDATE) else { return Ok(()) };
    let on: Vec<&str> = saved.split(',').collect();
    let r = (|| -> std::io::Result<()> {
        if on.contains(&"folders") {
            set_verb("Directory", "%V", target)?;
            set_verb("Drive", "%1", target)?;
        }
        if on.contains(&"win_e") {
            set_win_e_key(target)?;
        }
        Ok(())
    })()
    .map_err(|e| e.to_string());
    tidy_save_key();
    r
}

/// Folders and drives switch. Turning it off also turns Win+E off.
#[tauri::command]
pub fn set_open_folders(on: bool) -> Result<Status, String> {
    if on {
        let me = exe()?;
        check_installed(&me)?;
        let me = me.to_string_lossy().into_owned();
        (|| -> std::io::Result<()> {
            set_verb("Directory", "%V", &me)?;
            set_verb("Drive", "%1", &me)
        })()
        .map_err(|e| e.to_string())?;
    } else {
        unregister_all()?;
    }
    default_explorer_status()
}

/// Win+E switch. Only allowed while the folders switch is on.
#[tauri::command]
pub fn set_win_e(on: bool) -> Result<Status, String> {
    if on {
        let me = exe()?;
        check_installed(&me)?;
        if !folders_on() {
            return Err("Turn on “Open folders and drives in RDX Explorer” first.".into());
        }
        set_win_e_key(&me.to_string_lossy()).map_err(|e| e.to_string())?;
    } else {
        clear_win_e_key().map_err(|e| e.to_string())?;
        tidy_save_key();
    }
    default_explorer_status()
}

/// Repair a registration that points at an exe that no longer exists:
/// re-point it at this copy if this copy is installed, otherwise remove the takeover.
/// Returns a message describing what was done, or None if nothing needed fixing.
pub fn heal() -> Option<String> {
    let me = exe().ok()?;
    let cmds = registered_cmds();
    let broken = cmds.iter().map(|c| exe_from_cmd(c)).any(|p| lower(&p) != lower(&me) && !p.is_file());
    if !broken {
        return None;
    }
    if check_installed(&me).is_ok() {
        let s = me.to_string_lossy().into_owned();
        let had_win_e = win_e_on();
        let ok = (|| -> std::io::Result<()> {
            if verb_cmd("Directory").is_some() {
                set_verb("Directory", "%V", &s)?;
            }
            if verb_cmd("Drive").is_some() {
                set_verb("Drive", "%1", &s)?;
            }
            if had_win_e {
                set_win_e_key(&s)?;
            }
            Ok(())
        })();
        if ok.is_ok() {
            return Some("Folder opening was pointing at a copy of RDX Explorer that no longer exists. It now uses this copy.".into());
        }
    }
    match unregister_all() {
        Ok(()) => Some("Folder opening was pointing at a copy of RDX Explorer that no longer exists, so it has been handed back to Windows. Turn it on again from an installed copy.".into()),
        Err(e) => Some(format!("Folder opening points at a missing copy of RDX Explorer and couldn't be repaired ({e}). Run tools\\restore-file-explorer.reg.")),
    }
}

/// Startup: repair silently and keep the message for the UI.
pub fn heal_on_start() {
    if let Some(msg) = heal() {
        *NOTICE.lock().unwrap() = Some(msg);
    }
}

/// The Settings "Fix" button.
#[tauri::command]
pub fn repair_default_explorer() -> Result<Status, String> {
    if let Some(msg) = heal() {
        *NOTICE.lock().unwrap() = Some(msg);
    }
    default_explorer_status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_registered_commands() {
        assert_eq!(exe_from_cmd(r#""C:\a b\rdx-explorer.exe" "%V""#), PathBuf::from(r"C:\a b\rdx-explorer.exe"));
        assert_eq!(exe_from_cmd(r#""C:\x\rdx-explorer.exe""#), PathBuf::from(r"C:\x\rdx-explorer.exe"));
        assert_eq!(exe_from_cmd(r"C:\Program Files\OneCommander\OneCommander.exe -a"), PathBuf::from(r"C:\Program Files\OneCommander\OneCommander.exe"));
        assert_eq!(program_name(r#""C:\Program Files\OneCommander\OneCommander.exe" -"%1""#), "OneCommander");
    }

    #[test]
    fn only_installed_copies_may_take_over() {
        let local = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap());
        let pf = PathBuf::from(std::env::var("ProgramFiles").unwrap());
        assert!(check_installed(&local.join(r"RDX Explorer\rdx-explorer.exe")).is_ok());
        assert!(check_installed(&pf.join(r"RDX Explorer\rdx-explorer.exe")).is_ok());
        // Portable copies, look-alike folders and the build output are refused.
        assert!(check_installed(Path::new(r"C:\Users\x\Downloads\rdx-explorer.exe")).is_err());
        assert!(check_installed(&local.join(r"RDX Explorer Old\rdx-explorer.exe")).is_err());
        assert!(check_installed(Path::new(r"C:\dev\RDX Explorer\src-tauri\target\release\rdx-explorer.exe")).is_err());
        // Anything inside a OneDrive folder is refused.
        for c in cloud_folders() {
            assert!(check_installed(&c.join(r"Documents\rdx-explorer.exe")).is_err());
        }
    }
}

/// The folder a launch asked for (first argument that isn't a switch), if any.
pub fn start_path(args: &[String]) -> Option<String> {
    args.iter()
        .skip(1)
        .find(|a| !a.starts_with('-') && !a.trim().is_empty())
        .map(|a| a.trim().trim_matches('"').to_string())
}
