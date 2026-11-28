//! Which programs have a file open. Used when a delete fails with "in use", so the message can
//! say "Word has Quote.docx open" instead of leaving the user to guess.
//!
//! Asks the Windows Restart Manager (the same thing the "File In Use" dialog in File Explorer
//! uses): register the files with a session and RmGetList names the processes holding them.
//! It only knows about files, so for a folder its files are registered (a few hundred at most).
//! A process that merely has the folder itself as its working directory, such as a terminal,
//! isn't reported.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Don't walk a folder forever: enough to catch what's open in a project folder.
const MAX_FILES: usize = 300;
/// With this many files or fewer, each file gets its own lookup so the dialog can say which
/// file each program holds. Above it, only the programs are listed.
const PER_FILE_LIMIT: usize = 25;

#[derive(Serialize, Clone, Default, Debug, PartialEq, Eq)]
pub struct Locker {
    /// Friendly name from Windows ("Microsoft Word", "Windows Explorer"); falls back to the exe name.
    pub name: String,
    /// Exe file name ("WINWORD.EXE"), if it could be read.
    pub exe: String,
    pub pid: u32,
    /// Files this program holds, as given (or found under a given folder). Empty when unknown.
    pub files: Vec<String>,
}

fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn utf16z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Files under `paths`: a file is itself, a folder is walked (depth first) up to MAX_FILES.
fn collect_files(paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<std::path::PathBuf> = paths.iter().rev().map(std::path::PathBuf::from).collect();
    while let Some(p) = stack.pop() {
        if out.len() >= MAX_FILES {
            break;
        }
        if p.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                let mut kids: Vec<_> = rd.flatten().map(|e| e.path()).collect();
                kids.sort();
                stack.extend(kids.into_iter().rev());
            }
        } else if p.is_file() {
            out.push(p.to_string_lossy().into_owned());
        }
    }
    out
}

/// Exe file name of a running process ("WINWORD.EXE"), if it can be opened.
fn exe_name(pid: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// One Restart Manager session: the processes holding any of `files` (pid → friendly name).
fn holders(files: &[String]) -> BTreeMap<u32, String> {
    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    use windows_sys::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY, RM_PROCESS_INFO,
    };
    let mut out = BTreeMap::new();
    if files.is_empty() {
        return out;
    }
    let wides: Vec<Vec<u16>> = files.iter().map(|f| wide(f)).collect();
    let ptrs: Vec<*const u16> = wides.iter().map(|w| w.as_ptr()).collect();
    unsafe {
        let mut session = 0u32;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        if RmStartSession(&mut session, 0, key.as_mut_ptr()) != 0 {
            return out;
        }
        if RmRegisterResources(session, ptrs.len() as u32, ptrs.as_ptr(), 0, std::ptr::null(), 0, std::ptr::null()) == 0 {
            let (mut needed, mut got, mut reasons) = (0u32, 0u32, 0u32);
            // First call sizes the list; a process can start or stop in between, so allow a retry.
            for _ in 0..3 {
                let r = RmGetList(session, &mut needed, &mut got, std::ptr::null_mut(), &mut reasons);
                if r == 0 {
                    break; // nothing holds them
                }
                if r != ERROR_MORE_DATA || needed == 0 {
                    break;
                }
                let mut infos: Vec<RM_PROCESS_INFO> = vec![std::mem::zeroed(); needed as usize];
                got = needed;
                let r = RmGetList(session, &mut needed, &mut got, infos.as_mut_ptr(), &mut reasons);
                if r == 0 {
                    for i in &infos[..got as usize] {
                        out.insert(i.Process.dwProcessId, utf16z(&i.strAppName));
                    }
                    break;
                }
                if r != ERROR_MORE_DATA {
                    break;
                }
            }
        }
        RmEndSession(session);
    }
    out
}

/// The programs that have any of `paths` (files, or files inside the given folders) open.
/// Empty when nothing holds them, or when Windows couldn't say.
pub fn locked_by_paths(paths: &[String]) -> Vec<Locker> {
    let files = collect_files(paths);
    let all = holders(&files);
    if all.is_empty() {
        return Vec::new();
    }
    let mut lockers: BTreeMap<u32, Locker> = all
        .iter()
        .map(|(&pid, name)| {
            let exe = exe_name(pid);
            let name = if name.trim().is_empty() { exe.clone() } else { name.clone() };
            (pid, Locker { name, exe, pid, files: Vec::new() })
        })
        .collect();
    if files.len() <= PER_FILE_LIMIT {
        for f in &files {
            for pid in holders(std::slice::from_ref(f)).keys() {
                if let Some(l) = lockers.get_mut(pid) {
                    l.files.push(f.clone());
                }
            }
        }
    }
    lockers.into_values().collect()
}

/// UI: "what's holding these?" after a delete or move failed.
#[tauri::command]
pub async fn locked_by(paths: Vec<String>) -> Vec<Locker> {
    tauri::async_runtime::spawn_blocking(move || locked_by_paths(&paths))
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rdx-locks-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_this_process_when_it_holds_the_file() {
        let d = tmp("held");
        let held = d.join("sub").join("open.txt");
        fs::create_dir_all(held.parent().unwrap()).unwrap();
        fs::write(&held, "x").unwrap();
        fs::write(d.join("free.txt"), "y").unwrap();
        // share_mode 0: nobody else may open it, so the Restart Manager must report us.
        let _f = OpenOptions::new().read(true).share_mode(0).open(&held).unwrap();

        // Asking about the folder finds the file inside it and names this process.
        let got = locked_by_paths(&[d.to_string_lossy().into_owned()]);
        let me = std::process::id();
        let l = got.iter().find(|l| l.pid == me).expect("this process should be listed");
        assert!(!l.name.is_empty());
        assert!(l.files.iter().any(|f| f.ends_with("open.txt")));
        assert!(!l.files.iter().any(|f| f.ends_with("free.txt")));

        // A file nobody holds reports nothing.
        assert!(locked_by_paths(&[d.join("free.txt").to_string_lossy().into_owned()]).is_empty());

        drop(_f);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn folder_walk_is_bounded() {
        let d = tmp("many");
        for i in 0..(MAX_FILES + 20) {
            fs::write(d.join(format!("{i}.txt")), "").unwrap();
        }
        assert_eq!(collect_files(&[d.to_string_lossy().into_owned()]).len(), MAX_FILES);
        fs::remove_dir_all(d).unwrap();
    }
}
