// RDX Explorer — native backend.
// Every command takes and returns plain Windows paths ("C:\\Users\\me").
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, State};

#[derive(Serialize)]
struct Entry {
    name: String,
    dir: bool,
    size: u64,
    mtime: f64,
    hidden: bool,
}

#[derive(Serialize)]
struct Drive {
    name: String,
    label: String,
    total: u64,
    free: u64,
    kind: String,
}

#[derive(Serialize)]
struct InitInfo {
    drives: Vec<Drive>,
    home: String,
    known: Vec<(String, String)>,
    /// Folder this launch was asked to open (folder double-click / "Open in RDX Explorer").
    start: Option<String>,
}

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn list_drives() -> Vec<Drive> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let w = wide(&root);
        let kind = match unsafe { GetDriveTypeW(w.as_ptr()) } {
            2 => "removable",
            3 => "fixed",
            4 => "network",
            5 => "cdrom",
            6 => "ram",
            _ => "unknown",
        };
        let mut name_buf = [0u16; 261];
        let ok = unsafe {
            GetVolumeInformationW(
                w.as_ptr(),
                name_buf.as_mut_ptr(),
                name_buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        let mut label = String::new();
        if ok != 0 {
            let end = name_buf.iter().position(|&c| c == 0).unwrap_or(0);
            label = String::from_utf16_lossy(&name_buf[..end]);
        }
        let (mut free, mut total) = (0u64, 0u64);
        unsafe {
            GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, std::ptr::null_mut());
        }
        // Skip empty optical drives / card readers with no media.
        if total == 0 && (kind == "cdrom" || kind == "removable") {
            continue;
        }
        if label.is_empty() {
            label = match kind {
                "fixed" => "Local Disk",
                "network" => "Network Drive",
                "removable" => "USB Drive",
                "cdrom" => "DVD Drive",
                _ => "Drive",
            }
            .to_string();
        }
        out.push(Drive { name: format!("{letter}:"), label, total, free, kind: kind.into() });
    }
    out
}

#[tauri::command]
async fn init() -> InitInfo {
    let s = |p: Option<PathBuf>| p.map(|p| p.to_string_lossy().into_owned());
    let mut known = Vec::new();
    for (name, p) in [
        ("Desktop", dirs::desktop_dir()),
        ("Documents", dirs::document_dir()),
        ("Downloads", dirs::download_dir()),
        ("Pictures", dirs::picture_dir()),
        ("Music", dirs::audio_dir()),
        ("Videos", dirs::video_dir()),
    ] {
        if let Some(p) = s(p) {
            known.push((name.to_string(), p));
        }
    }
    InitInfo {
        drives: list_drives(),
        home: s(dirs::home_dir()).unwrap_or_else(|| "C:\\".into()),
        known,
        start: defexp::start_path(&std::env::args().collect::<Vec<_>>()),
    }
}

#[tauri::command]
async fn drives() -> Vec<Drive> {
    list_drives()
}

mod defexp;
mod locks;
mod update;
mod places;
mod sysmon;
mod wine;

/// The app's version, shown in the top bar and Customise.
#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
mod shell;
mod term;

/// Runs `f` on the UI thread with the window handle and waits for the result.
async fn on_ui<R: Send + 'static>(
    window: &tauri::WebviewWindow,
    f: impl FnOnce(windows::Win32::Foundation::HWND) -> R + Send + 'static,
) -> Result<R, String> {
    let raw = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    let (tx, rx) = std::sync::mpsc::channel();
    window
        .run_on_main_thread(move || {
            let _ = tx.send(f(windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void)));
        })
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || rx.recv().map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// The real Windows right-click menu. Returns the chosen verb ("" if none known, null if dismissed).
#[tauri::command]
async fn shell_menu(window: tauri::WebviewWindow, paths: Vec<String>, background: bool) -> Result<Option<String>, String> {
    on_ui(&window, move |hwnd| shell::context_menu(hwnd, &paths, background).map_err(|e| e.message()))
        .await?
}

/// Drag files out of RDX into other apps (and back into RDX's own panes).
#[tauri::command]
async fn drag_out(window: tauri::WebviewWindow, paths: Vec<String>) -> Result<u32, String> {
    on_ui(&window, move |hwnd| shell::drag_out(hwnd, &paths).map_err(|e| e.message()))
        .await?
}

#[tauri::command]
async fn properties(window: tauri::WebviewWindow, path: String) -> Result<(), String> {
    on_ui(&window, move |hwnd| shell::properties(hwnd, &path)).await.map(|_| ())
}

/// Windows' own "Map network drive" / "Disconnect network drive" dialogs.
#[tauri::command]
async fn network_drive_dialog(window: tauri::WebviewWindow, disconnect: bool) -> Result<(), String> {
    use windows_sys::Win32::NetworkManagement::WNet::{WNetConnectionDialog, WNetDisconnectDialog};
    on_ui(&window, move |hwnd| unsafe {
        let h = hwnd.0 as _;
        if disconnect { WNetDisconnectDialog(h, 1) } else { WNetConnectionDialog(h, 1) }
    })
    .await
    .map(|_| ())
}

#[tauri::command]
async fn open_terminal(path: String, shell: Option<String>, admin: Option<bool>) -> Result<(), String> {
    use std::process::Command;
    if admin == Some(true) {
        return open_terminal_admin(&path, shell.as_deref());
    }
    // Plain "open terminal" uses Windows Terminal's default profile; a named shell opens that shell.
    let exe = match shell.as_deref() {
        Some("cmd") => Some("cmd.exe"),
        Some("pwsh") => Some("pwsh.exe"),
        Some("powershell") => Some("powershell.exe"),
        _ => None,
    };
    let mut wt = Command::new("wt.exe");
    wt.args(["-d", &path]);
    if let Some(e) = exe {
        wt.arg(e);
    }
    if wt.spawn().is_ok() {
        return Ok(());
    }
    let exe = exe.unwrap_or("powershell.exe");
    let mut c = Command::new(exe);
    if exe != "cmd.exe" {
        c.arg("-NoExit");
    }
    c
        .current_dir(&path)
        .creation_flags_new_console()
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Runs `file params` elevated (the UAC prompt). Returns the ShellExecute code (> 32 = started).
fn run_as_admin(file: &str, params: &str) -> isize {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let (op, f, p) = (wide("runas"), wide(file), wide(params));
    unsafe { ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), f.as_ptr(), p.as_ptr(), std::ptr::null(), SW_SHOWNORMAL) as isize }
}

/// Opens PowerShell or CMD as administrator in `path`: Windows Terminal if it's installed, else the shell's own window.
fn open_terminal_admin(path: &str, shell: Option<&str>) -> Result<(), String> {
    // "C:\" must not end in a backslash or it escapes the closing quote.
    let dir = if path.ends_with('\\') { format!("{path}.") } else { path.to_string() };
    let exe = match shell {
        Some("cmd") => "cmd.exe",
        Some("pwsh") => "pwsh.exe",
        _ => "powershell.exe",
    };
    let mut r = run_as_admin("wt.exe", &format!("-d \"{dir}\" {exe}"));
    // 2/3 = Windows Terminal not found: fall back to the plain console window.
    if r == 2 || r == 3 {
        let params = if exe == "cmd.exe" {
            format!("/k cd /d \"{dir}\"")
        } else {
            format!("-NoExit -Command \"Set-Location -LiteralPath '{}'\"", dir.replace('\'', "''"))
        };
        r = run_as_admin(exe, &params);
    }
    match r {
        r if r > 32 => Ok(()),
        5 | 1223 => Err("Cancelled: Windows didn't get administrator permission".into()),
        r => Err(format!("Couldn't start it as administrator (code {r})")),
    }
}

trait NewConsole {
    fn creation_flags_new_console(&mut self) -> &mut Self;
}
impl NewConsole for std::process::Command {
    fn creation_flags_new_console(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(0x0000_0010) // CREATE_NEW_CONSOLE
    }
}

/// Shared folders on a server (for paths like \\server).
fn list_shares(server: &str) -> Result<Vec<Entry>, String> {
    use windows_sys::Win32::NetworkManagement::NetManagement::NetApiBufferFree;
    use windows_sys::Win32::Storage::FileSystem::{NetShareEnum, SHARE_INFO_1};
    let w = wide(server);
    let mut buf: *mut u8 = std::ptr::null_mut();
    let (mut read, mut total) = (0u32, 0u32);
    let rc = unsafe { NetShareEnum(w.as_ptr(), 1, &mut buf, u32::MAX, &mut read, &mut total, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(format!("Couldn't list shares on {server} (error {rc}). Check the name and that you're signed in to it."));
    }
    let mut out = Vec::new();
    unsafe {
        let items = std::slice::from_raw_parts(buf as *const SHARE_INFO_1, read as usize);
        for it in items {
            // 0 = disk share; skip printers, IPC and admin ($) shares.
            if it.shi1_type & 0xFF != 0 {
                continue;
            }
            let mut len = 0;
            while *it.shi1_netname.add(len) != 0 {
                len += 1;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(it.shi1_netname, len));
            out.push(Entry { name, dir: true, size: 0, mtime: 0.0, hidden: it.shi1_type & 0x8000_0000 != 0 });
        }
        NetApiBufferFree(buf as _);
    }
    Ok(out)
}

#[tauri::command]
async fn list_dir(path: String) -> Result<Vec<Entry>, String> {
    use std::os::windows::fs::MetadataExt;
    let trimmed = path.trim_end_matches('\\');
    if let Some(server) = trimmed.strip_prefix("\\\\") {
        if !server.contains('\\') {
            let s = trimmed.to_string();
            return tauri::async_runtime::spawn_blocking(move || list_shares(&s)).await.map_err(|e| e.to_string())?;
        }
    }
    let rd = fs::read_dir(&path).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        // DirEntry::metadata on Windows comes from the directory scan itself (fast, no follow).
        let Ok(md) = e.metadata() else { continue };
        let attrs = md.file_attributes();
        let dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0);
        out.push(Entry {
            name: e.file_name().to_string_lossy().into_owned(),
            dir,
            size: if dir { 0 } else { md.len() },
            mtime,
            // Like File Explorer: only the Hidden flag hides. Cloud folders (Autodesk Desktop
            // Connector, OneDrive) are often System-only and must stay visible.
            hidden: attrs & FILE_ATTRIBUTE_HIDDEN != 0,
        });
    }
    Ok(out)
}

/// Open a file or folder with its default Windows handler.
#[tauri::command]
async fn open_path(path: String) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let file = wide(&path);
    let op = wide("open");
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute returns a value > 32 on success.
    if (r as isize) > 32 {
        Ok(())
    } else {
        Err(format!("Windows couldn't open this item (code {})", r as isize))
    }
}

/// Show an item selected in Windows File Explorer.
#[tauri::command]
async fn reveal(path: String) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{path}\""))
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn rename_path(from: String, to: String) -> Result<(), String> {
    let to_p = Path::new(&to);
    // Allow case-only renames (same file), otherwise refuse to overwrite.
    if to_p.exists() && !from.eq_ignore_ascii_case(&to) {
        return Err("An item with that name already exists.".into());
    }
    fs::rename(&from, &to).map_err(|e| e.to_string())
}

#[tauri::command]
async fn make_dir(path: String) -> Result<(), String> {
    fs::create_dir(&path).map_err(|e| e.to_string())
}

#[tauri::command]
async fn make_file(path: String) -> Result<(), String> {
    fs::File::create_new(&path).map(|_| ()).map_err(|e| e.to_string())
}

/// Send items to the Recycle Bin (never a permanent delete).
#[tauri::command]
async fn trash_paths(paths: Vec<String>) -> Result<(), String> {
    trash::delete_all(&paths).map_err(|e| e.to_string())
}

fn unique_target(dest: &Path, name: &str) -> PathBuf {
    let first = dest.join(name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut i = 2;
    loop {
        let cand = dest.join(format!("{stem} ({i}){ext}"));
        if !cand.exists() {
            return cand;
        }
        i += 1;
    }
}

/// Sums file sizes under a path (follows no links; unreadable folders are skipped).
fn tree_size(p: &Path, files: &mut u64, dirs: &mut u64) -> u64 {
    let Ok(md) = fs::symlink_metadata(p) else { return 0 };
    if !md.is_dir() {
        *files += 1;
        return md.len();
    }
    *dirs += 1;
    let mut total = 0;
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            total += tree_size(&e.path(), files, dirs);
        }
    }
    total
}

#[derive(Serialize)]
struct SizeInfo {
    bytes: u64,
    files: u64,
    dirs: u64,
}

#[tauri::command]
async fn dir_size(path: String) -> SizeInfo {
    tauri::async_runtime::spawn_blocking(move || {
        let (mut files, mut dirs) = (0, 0);
        let bytes = tree_size(Path::new(&path), &mut files, &mut dirs);
        SizeInfo { bytes, files, dirs: dirs.saturating_sub(1) }
    })
    .await
    .unwrap_or(SizeInfo { bytes: 0, files: 0, dirs: 0 })
}

#[derive(Serialize, Clone)]
struct Progress {
    done: u64,
    total: u64,
    name: String,
    copy: bool,
}

/// Tracks bytes copied and emits throttled "transfer-progress" events.
struct Reporter {
    /// None in tests (no window to report to).
    app: Option<AppHandle>,
    done: u64,
    total: u64,
    copy: bool,
    last: Instant,
}

impl Reporter {
    fn tick(&mut self, name: &str, force: bool) {
        if force || self.last.elapsed().as_millis() >= 120 {
            self.last = Instant::now();
            let Some(app) = &self.app else { return };
            let _ = app.emit(
                "transfer-progress",
                Progress { done: self.done, total: self.total, name: name.to_string(), copy: self.copy },
            );
        }
    }
}

fn copy_file_progress(src: &Path, dst: &Path, rep: &mut Reporter) -> std::io::Result<()> {
    use std::io::Write;
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut input = fs::File::open(src)?;
    let mut output = fs::File::create(dst)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        rep.done += n as u64;
        rep.tick(&name, false);
    }
    // Keep the original timestamps and attributes like Explorer does.
    if let Ok(md) = fs::metadata(src) {
        if let Ok(t) = md.modified() {
            let _ = output.set_modified(t);
        }
        let _ = fs::set_permissions(dst, md.permissions());
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path, rep: &mut Reporter) -> std::io::Result<()> {
    if fs::symlink_metadata(src)?.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_recursive(&e.path(), &dst.join(e.file_name()), rep)?;
        }
        Ok(())
    } else {
        copy_file_progress(src, dst, rep)
    }
}

/// Make room for `src` at `dst` when one is a folder and the other a file (can't merge those):
/// the item in the way goes to the Recycle Bin.
fn clear_kind_clash(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Ok(dm) = fs::symlink_metadata(dst) {
        if dm.is_dir() != fs::symlink_metadata(src)?.is_dir() {
            trash::delete(dst).map_err(|e| std::io::Error::other(e.to_string()))?;
        }
    }
    Ok(())
}

/// A read-only file can't be overwritten until the flag is cleared (File Explorer does the same).
fn make_writable(p: &Path) {
    if let Ok(md) = fs::metadata(p) {
        let mut perm = md.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }
}

/// Copy, replacing what's there: folders merge (files with the same name are overwritten,
/// everything else in the destination stays), files overwrite.
fn copy_replace(src: &Path, dst: &Path, rep: &mut Reporter) -> std::io::Result<()> {
    clear_kind_clash(src, dst)?;
    if fs::symlink_metadata(src)?.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_replace(&e.path(), &dst.join(e.file_name()), rep)?;
        }
        Ok(())
    } else {
        make_writable(dst);
        copy_file_progress(src, dst, rep)
    }
}

/// Move, replacing what's there (same merge rules as `copy_replace`).
fn move_replace(src: &Path, dst: &Path, rep: &mut Reporter) -> std::io::Result<()> {
    clear_kind_clash(src, dst)?;
    let src_dir = fs::symlink_metadata(src)?.is_dir();
    if src_dir && dst.is_dir() {
        for e in fs::read_dir(src)? {
            let e = e?;
            move_replace(&e.path(), &dst.join(e.file_name()), rep)?;
        }
        return fs::remove_dir(src);
    }
    if !src_dir {
        make_writable(dst);
    }
    // Same drive: a rename (replaces an existing file). Otherwise copy, then remove the original.
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let (mut f, mut d) = (0, 0);
    rep.total += tree_size(src, &mut f, &mut d);
    copy_replace(src, dst, rep)?;
    if src_dir {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

/// Names in `dest` that the given items would clash with, for asking before a copy or move.
#[tauri::command]
fn transfer_clashes(srcs: Vec<String>, dest: String) -> Vec<String> {
    let dest_p = PathBuf::from(&dest);
    srcs.iter()
        .filter_map(|s| {
            let src = PathBuf::from(s);
            let name = src.file_name()?.to_string_lossy().into_owned();
            let target = dest_p.join(&name);
            // Same item (copying into its own folder) isn't a clash: that makes a copy.
            let same = src.parent().map(|p| p.to_string_lossy().trim_end_matches('\\').to_lowercase())
                == Some(dest.trim_end_matches('\\').to_lowercase());
            (!same && fs::symlink_metadata(&target).is_ok()).then_some(name)
        })
        .collect()
}

/// Copy or move items into a folder. What happens when a name is already taken depends on
/// `mode`: "rename" (default) gives " (2)" style names, "replace" overwrites (folders merge),
/// "skip" leaves those items where they are.
/// Emits "transfer-progress" events while bytes are being copied.
#[tauri::command]
async fn transfer(app: AppHandle, srcs: Vec<String>, dest: String, copy: bool, mode: Option<String>) -> Result<u32, String> {
    let mode = mode.unwrap_or_else(|| "rename".into());
    tauri::async_runtime::spawn_blocking(move || transfer_blocking(Some(app), srcs, dest, copy, &mode))
        .await
        .map_err(|e| e.to_string())?
}

fn transfer_blocking(app: Option<AppHandle>, srcs: Vec<String>, dest: String, copy: bool, mode: &str) -> Result<u32, String> {
    let mut rep = Reporter { app, done: 0, total: 0, copy, last: Instant::now() };
    if copy {
        let (mut f, mut d) = (0, 0);
        rep.total = srcs.iter().map(|s| tree_size(Path::new(s), &mut f, &mut d)).sum();
    }
    let dest_p = PathBuf::from(&dest);
    if !dest_p.is_dir() {
        return Err("The destination folder doesn't exist.".into());
    }
    // Compare paths case-insensitively, with either slash, without a trailing one.
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let dest_norm = norm(&dest);
    let mut count = 0;
    for s in &srcs {
        let src = PathBuf::from(s);
        let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        let src_norm = norm(s);
        if dest_norm == src_norm || dest_norm.starts_with(&format!("{src_norm}\\")) {
            return Err(format!("Can't put “{name}” inside itself."));
        }
        let parent_norm = src.parent().map(|p| norm(&p.to_string_lossy())).unwrap_or_default();
        if !copy && parent_norm == dest_norm {
            continue; // already there
        }
        let taken = fs::symlink_metadata(dest_p.join(&name)).is_ok();
        // Copying into the item's own folder always makes "name (2)"; it can't replace itself.
        let own_folder = parent_norm == dest_norm;
        if taken && !own_folder && mode == "skip" {
            continue;
        }
        if taken && !own_folder && mode == "replace" {
            let target = dest_p.join(&name);
            let target_norm = norm(&target.to_string_lossy());
            if src_norm.starts_with(&format!("{target_norm}\\")) {
                return Err(format!("Can't replace “{name}”: it contains what you're {}.", if copy { "copying" } else { "moving" }));
            }
            if copy {
                copy_replace(&src, &target, &mut rep)
            } else {
                move_replace(&src, &target, &mut rep)
            }
            .map_err(|e| format!("{name}: {e}"))?;
            count += 1;
            continue;
        }
        let target = unique_target(&dest_p, &name);
        if copy {
            copy_recursive(&src, &target, &mut rep).map_err(|e| format!("{name}: {e}"))?;
        } else if fs::rename(&src, &target).is_err() {
            // Different drive: copy then remove the original.
            let (mut f, mut d) = (0, 0);
            rep.total += tree_size(&src, &mut f, &mut d);
            copy_recursive(&src, &target, &mut rep).map_err(|e| format!("{name}: {e}"))?;
            if src.is_dir() {
                fs::remove_dir_all(&src)
            } else {
                fs::remove_file(&src)
            }
            .map_err(|e| format!("{name}: {e}"))?;
        }
        count += 1;
    }
    rep.tick("", true);
    Ok(count)
}

/// Watches the folders currently on screen and emits "fs-change" with the folder path.
#[derive(Default)]
struct WatchState(Mutex<Option<notify::RecommendedWatcher>>);

#[tauri::command]
fn watch_dirs(app: AppHandle, state: State<'_, WatchState>, paths: Vec<String>) -> Result<(), String> {
    use notify::{RecursiveMode, Watcher};
    let handle = app.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            let mut seen = std::collections::HashSet::new();
            for p in ev.paths {
                if let Some(parent) = p.parent() {
                    let s = parent.to_string_lossy().into_owned();
                    if seen.insert(s.clone()) {
                        let _ = handle.emit("fs-change", s);
                    }
                }
            }
        }
    })
    .map_err(|e| e.to_string())?;
    for p in &paths {
        // Network shares or vanished folders can refuse a watch; just skip them.
        let _ = watcher.watch(Path::new(p), RecursiveMode::NonRecursive);
    }
    *state.0.lock().unwrap() = Some(watcher);
    Ok(())
}

/// First 32 KB of a file as text, for the preview panel. Errors on binary files.
#[tauri::command]
async fn read_text(path: String) -> Result<String, String> {
    let mut f = fs::File::open(&path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 32 * 1024];
    let n = f.read(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(n);
    if buf.contains(&0) {
        return Err("binary".into());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn main() {
    // Undo "Replace File Explorer" with no window: used by the uninstaller and from a command line.
    // Must run before the single-instance plugin, which would otherwise hand it to a running copy.
    let args: Vec<String> = std::env::args().collect();
    let has = |f: &str| args.iter().any(|a| a.eq_ignore_ascii_case(f));
    if has("--unregister-default") {
        // During an update the installer has saved the switches and puts them back afterwards,
        // so the old uninstaller only needs the Win+E agent out of the way.
        let r = if defexp::updating() { Ok(()) } else { defexp::unregister_all() };
        // Wait for the agent and any open window to really exit, so the uninstaller can delete
        // the exe (it deletes straight after closing the app, before the process is gone).
        wine::disable_and_wait();
        wine::close_other_copies();
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }
    // Installer hooks (windows/hooks.nsh), run from a temporary copy of the new exe.
    if has("--prepare-update") {
        defexp::prepare_update();
        std::process::exit(0);
    }
    if let Some(i) = args.iter().position(|a| a.eq_ignore_ascii_case("--finish-update")) {
        let target = args.get(i + 1).cloned().unwrap_or_default();
        let ok = !target.is_empty() && std::path::Path::new(&target).is_file() && defexp::finish_update(&target).is_ok();
        std::process::exit(if ok { 0 } else { 1 });
    }
    // The background Win+E catcher: no window, no Tauri (see wine.rs).
    if std::env::args().any(|a| a == wine::ARG) {
        std::process::exit(wine::run_agent());
    }
    // Never leave Windows pointing at a missing exe: repair or remove a broken takeover first.
    defexp::heal_on_start();
    // Win+E is switched on but the catcher isn't running yet (e.g. right after an update).
    wine::ensure_running();

    tauri::Builder::default()
        // A second launch (Win+E, a folder double-click) hands its folder to the running window instead.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            use tauri::Manager;
            let _ = app.emit("open-path", defexp::start_path(&argv));
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .manage(WatchState::default())
        .manage(term::Terms::default())
        .invoke_handler(tauri::generate_handler![
            init, drives, list_dir, open_path, reveal, rename_path, make_dir, trash_paths, transfer, transfer_clashes,
            read_text, dir_size, watch_dirs, shell_menu, drag_out, properties, network_drive_dialog, open_terminal, make_file,
            term::term_open, term::term_write, term::term_resize, term::term_close,
            defexp::default_explorer_status, defexp::set_open_folders, defexp::set_win_e,
            defexp::repair_default_explorer, places::cloud_places, app_version, sysmon::sys_stats, locks::locked_by,
            update::update_check, update::update_install
        ])
        .run(tauri::generate_context!())
        .expect("error while running RDX Explorer");
}

#[cfg(test)]
mod transfer_tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rdx-transfer-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }
    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    /// src/Folder {a.txt="new", sub/b.txt="new"}, src/file.txt="new"
    /// dst/Folder {a.txt="old" (read-only), keep.txt="old"}, dst/file.txt="old"
    fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp(tag);
        let (src, dst) = (root.join("src"), root.join("dst"));
        write(&src.join("Folder/a.txt"), "new");
        write(&src.join("Folder/sub/b.txt"), "new");
        write(&src.join("file.txt"), "new");
        write(&dst.join("Folder/a.txt"), "old");
        write(&dst.join("Folder/keep.txt"), "old");
        write(&dst.join("file.txt"), "old");
        let mut perm = fs::metadata(dst.join("Folder/a.txt")).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(dst.join("Folder/a.txt"), perm).unwrap();
        (root, src, dst)
    }
    fn items(src: &Path) -> Vec<String> {
        vec![s(&src.join("Folder")), s(&src.join("file.txt"))]
    }

    #[test]
    fn clashes_are_reported() {
        let (root, src, dst) = setup("clash");
        let mut c = transfer_clashes(items(&src), s(&dst));
        c.sort();
        assert_eq!(c, vec!["Folder", "file.txt"]);
        // Copying into the item's own folder isn't a clash.
        assert!(transfer_clashes(vec![s(&src.join("file.txt"))], s(&src)).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_replace_merges_and_overwrites() {
        let (root, src, dst) = setup("copyrep");
        assert_eq!(transfer_blocking(None, items(&src), s(&dst), true, "replace").unwrap(), 2);
        assert_eq!(read(&dst.join("file.txt")), "new");
        assert_eq!(read(&dst.join("Folder/a.txt")), "new"); // read-only file overwritten
        assert_eq!(read(&dst.join("Folder/sub/b.txt")), "new");
        assert_eq!(read(&dst.join("Folder/keep.txt")), "old"); // merged, not wiped
        assert!(!dst.join("file (2).txt").exists() && !dst.join("Folder (2)").exists());
        assert_eq!(read(&src.join("file.txt")), "new"); // copy keeps the originals
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_replace_merges_and_removes_source() {
        let (root, src, dst) = setup("moverep");
        assert_eq!(transfer_blocking(None, items(&src), s(&dst), false, "replace").unwrap(), 2);
        assert_eq!(read(&dst.join("file.txt")), "new");
        assert_eq!(read(&dst.join("Folder/a.txt")), "new");
        assert_eq!(read(&dst.join("Folder/sub/b.txt")), "new");
        assert_eq!(read(&dst.join("Folder/keep.txt")), "old");
        assert!(!src.join("Folder").exists() && !src.join("file.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keep_both_and_skip() {
        let (root, src, dst) = setup("keepskip");
        assert_eq!(transfer_blocking(None, items(&src), s(&dst), true, "rename").unwrap(), 2);
        assert_eq!(read(&dst.join("file (2).txt")), "new");
        assert_eq!(read(&dst.join("file.txt")), "old");
        assert!(dst.join("Folder (2)/sub/b.txt").exists());
        write(&src.join("extra.txt"), "x");
        let mut all = items(&src);
        all.push(s(&src.join("extra.txt")));
        assert_eq!(transfer_blocking(None, all, s(&dst), false, "skip").unwrap(), 1);
        assert_eq!(read(&dst.join("file.txt")), "old");
        assert!(src.join("file.txt").exists() && !src.join("extra.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_refuses_a_folder_that_contains_the_source() {
        let root = tmp("ancestor");
        write(&root.join("P/Q/P/x.txt"), "x");
        let r = transfer_blocking(None, vec![s(&root.join("P/Q/P"))], s(&root), false, "replace");
        assert!(r.is_err());
        assert!(root.join("P/Q/P/x.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
