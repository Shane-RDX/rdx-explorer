//! "Replace File Explorer": makes RDX Explorer the handler for folders, drives and Win+E.
//! Everything lives under HKEY_CURRENT_USER\Software\Classes (per-user, no admin, fully reversible).
//!
//! - Directory\shell and Drive\shell get an "rdxexplorer" verb set as the default, so
//!   double-clicking a folder or drive anywhere opens it here.
//! - The "This PC" CLSID's opennewwindow verb is what Win+E runs; pointing it at us takes over Win+E.
//!
//! Turning it off removes exactly these keys and restores any default verb that was there before.
//! explorer.exe itself is never touched, so "Show in File Explorer" keeps working either way.

use winreg::enums::*;
use winreg::RegKey;

const VERB: &str = "rdxexplorer";
const WIN_E: &str = r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";
const SAVE: &str = r"Software\RDX Explorer";

fn exe() -> Result<String, String> {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).map_err(|e| e.to_string())
}

fn hkcu() -> RegKey {
    RegKey::predef(HKEY_CURRENT_USER)
}

#[derive(serde::Serialize)]
pub struct Status {
    on: bool,
    /// Registered, but pointing at a different copy of RDX Explorer (e.g. an old build).
    stale: bool,
    /// Another program that currently owns Win+E (e.g. "OneCommander"), if any.
    other: Option<String>,
    exe: String,
}

fn win_e_cmd() -> Option<String> {
    hkcu().open_subkey(format!(r"{WIN_E}\shell\opennewwindow\command")).ok().and_then(|k| k.get_value("").ok())
}

/// "C:\Program Files\X\Thing.exe" -a  →  "Thing"
fn program_name(cmd: &str) -> String {
    let c = cmd.trim().trim_start_matches('"');
    let path = c.split(".exe").next().unwrap_or(c);
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

#[tauri::command]
pub fn default_explorer_status() -> Result<Status, String> {
    let me = exe()?;
    let cmd = win_e_cmd();
    let ours = cmd.as_deref().map(|c| c.to_lowercase().contains("rdx-explorer")).unwrap_or(false);
    let exact = cmd.as_deref().map(|c| c.to_lowercase().contains(&me.to_lowercase())).unwrap_or(false);
    let other = cmd.filter(|_| !ours).map(|c| program_name(&c)).filter(|n| !n.is_empty());
    Ok(Status { on: ours, stale: ours && !exact, other, exe: me })
}

fn set_verb(class: &str, arg: &str, me: &str) -> std::io::Result<()> {
    let (shell, _) = hkcu().create_subkey(format!(r"Software\Classes\{class}\shell"))?;
    // Remember a default verb someone else set, so turning off puts it back.
    if let Ok(prev) = shell.get_value::<String, _>("") {
        if prev != VERB {
            let (save, _) = hkcu().create_subkey(SAVE)?;
            save.set_value(format!("prev_{class}"), &prev)?;
        }
    }
    shell.set_value("", &VERB)?;
    let (verb, _) = shell.create_subkey(VERB)?;
    verb.set_value("", &"Open in RDX Explorer")?;
    verb.set_value("Icon", &format!("\"{me}\",0"))?;
    let (cmd, _) = verb.create_subkey("command")?;
    cmd.set_value("", &format!("\"{me}\" \"{arg}\""))?;
    Ok(())
}

fn clear_verb(class: &str) -> std::io::Result<()> {
    let path = format!(r"Software\Classes\{class}\shell");
    let Ok(shell) = hkcu().open_subkey_with_flags(&path, KEY_ALL_ACCESS) else { return Ok(()) };
    let _ = shell.delete_subkey_all(VERB);
    let prev: Option<String> = hkcu()
        .open_subkey_with_flags(SAVE, KEY_ALL_ACCESS)
        .ok()
        .and_then(|s| {
            let v = s.get_value(format!("prev_{class}")).ok();
            let _ = s.delete_value(format!("prev_{class}"));
            v
        });
    match prev {
        Some(p) => shell.set_value("", &p)?,
        None => {
            if shell.get_value::<String, _>("").ok().as_deref() == Some(VERB) {
                let _ = shell.delete_value("");
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn set_default_explorer(on: bool) -> Result<Status, String> {
    let me = exe()?;
    let r: std::io::Result<()> = (|| {
        if on {
            set_verb("Directory", "%V", &me)?;
            set_verb("Drive", "%1", &me)?;
            // Remember another program's Win+E (e.g. OneCommander) so turning off hands it back.
            if let Some(prev) = win_e_cmd() {
                if !prev.to_lowercase().contains("rdx-explorer") {
                    let (save, _) = hkcu().create_subkey(SAVE)?;
                    save.set_value("prev_WinE", &prev)?;
                }
            }
            let (k, _) = hkcu().create_subkey(format!(r"{WIN_E}\shell\opennewwindow\command"))?;
            k.set_value("", &format!("\"{me}\""))?;
            // An empty DelegateExecute makes Windows run our command instead of the built-in handler.
            k.set_value("DelegateExecute", &"")?;
        } else {
            clear_verb("Directory")?;
            clear_verb("Drive")?;
            let prev: Option<String> = hkcu().open_subkey_with_flags(SAVE, KEY_ALL_ACCESS).ok().and_then(|s| {
                let v = s.get_value("prev_WinE").ok();
                let _ = s.delete_value("prev_WinE");
                v
            });
            match prev {
                // Give Win+E back to whoever had it.
                Some(p) => {
                    let (k, _) = hkcu().create_subkey(format!(r"{WIN_E}\shell\opennewwindow\command"))?;
                    k.set_value("", &p)?;
                    k.set_value("DelegateExecute", &"")?;
                }
                // Nobody did: removing our key brings back the normal File Explorer.
                None => {
                    if win_e_cmd().map(|c| c.to_lowercase().contains("rdx-explorer")).unwrap_or(false) {
                        let _ = hkcu().delete_subkey_all(WIN_E);
                    }
                }
            }
        }
        Ok(())
    })();
    r.map_err(|e| e.to_string())?;
    default_explorer_status()
}

/// The folder a launch asked for (first argument that isn't a switch), if any.
pub fn start_path(args: &[String]) -> Option<String> {
    args.iter()
        .skip(1)
        .find(|a| !a.starts_with('-') && !a.trim().is_empty())
        .map(|a| a.trim().trim_matches('"').to_string())
}
