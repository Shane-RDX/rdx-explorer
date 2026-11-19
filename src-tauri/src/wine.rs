//! Win+E, the reliable way. Recent Windows 11 builds ignore the registry hand-over that
//! defexp.rs sets (the "This PC" opennewwindow verb), so Win+E kept opening File Explorer.
//!
//! When the Win+E switch is on, a tiny windowless copy of this exe (`--win-e-agent`) runs in the
//! background, started at sign-in from HKCU\...\Run. It watches the keyboard with a low-level
//! hook (the same way AutoHotkey does), swallows Win+E and opens RDX Explorer instead.
//!
//! - One agent at a time (named mutex).
//! - The agent quits by itself within a second once the Run entry is removed (switch off,
//!   uninstall, `--unregister-default`, `--prepare-update`), so turning it off never needs a sign-out.

use std::sync::atomic::{AtomicBool, Ordering};
use winreg::enums::*;
use winreg::RegKey;

pub const ARG: &str = "--win-e-agent";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "RDX Explorer Win+E";

fn run_key() -> Option<RegKey> {
    RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN, KEY_ALL_ACCESS).ok()
}

/// The command the Run entry starts, if the Win+E agent is switched on.
pub fn run_cmd() -> Option<String> {
    run_key().and_then(|k| k.get_value::<String, _>(RUN_NAME).ok())
}

/// Switch on: start at every sign-in, and start now (`me` is the exe that runs the agent).
pub fn enable(me: &str) -> std::io::Result<()> {
    let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN)?;
    k.set_value(RUN_NAME, &format!("\"{me}\" {ARG}"))?;
    let _ = std::process::Command::new(me).arg(ARG).spawn();
    Ok(())
}

const MUTEX: &str = "Local\\RDXExplorerWinEAgent\0";

/// An agent is running (it holds the named mutex for its whole life).
#[cfg(windows)]
fn agent_alive() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let name: Vec<u16> = MUTEX.encode_utf16().collect();
    unsafe {
        let h = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
        if h.is_null() {
            return false;
        }
        CloseHandle(h);
        true
    }
}

/// Close every other running rdx-explorer.exe (windows get WM_CLOSE, so they save and exit
/// normally) and wait until they have really exited, so an installer can replace or delete the
/// exe. Anything still running after 5 s is ended.
#[cfg(windows)]
pub fn close_other_copies() {
    use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_TERMINATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE};
    const SYNCHRONIZE: u32 = 0x0010_0000;

    let me = unsafe { GetCurrentProcessId() };
    let mut pids: Vec<u32> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let end = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..end]);
            if name.eq_ignore_ascii_case("rdx-explorer.exe") && e.th32ProcessID != me {
                pids.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    if pids.is_empty() {
        return;
    }
    unsafe extern "system" fn close_win(h: HWND, lp: LPARAM) -> BOOL {
        let pids = unsafe { &*(lp as *const Vec<u32>) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        if pids.contains(&pid) {
            unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
        }
        1
    }
    unsafe { EnumWindows(Some(close_win), &pids as *const Vec<u32> as LPARAM) };
    let handles: Vec<HANDLE> = pids
        .iter()
        .map(|&p| unsafe { OpenProcess(SYNCHRONIZE | PROCESS_TERMINATE, 0, p) })
        .filter(|h| !h.is_null())
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    for h in handles {
        let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u32;
        unsafe {
            if WaitForSingleObject(h, left) != WAIT_OBJECT_0 {
                TerminateProcess(h, 1);
                WaitForSingleObject(h, 2000);
            }
            CloseHandle(h);
        }
    }
}

/// Switch off and wait (up to 5 s) until the running agent has quit, so its exe can be
/// replaced or deleted. Works on agents from any version: they all quit once the Run entry is gone.
pub fn disable_and_wait() {
    disable();
    for _ in 0..50 {
        if !agent_alive() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Switch off: the running agent notices within a few seconds and quits.
pub fn disable() {
    if let Some(k) = run_key() {
        let _ = k.delete_value(RUN_NAME);
    }
}

/// Start the agent if it's switched on and not running (a second one quits straight away).
pub fn ensure_running() {
    if run_cmd().is_some() {
        if let Ok(me) = std::env::current_exe() {
            let _ = std::process::Command::new(me).arg(ARG).spawn();
        }
    }
}

#[cfg(windows)]
mod agent {
    use super::*;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, GetAsyncKeyState, KEYEVENTF_KEYUP, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, SetTimer, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
        WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
    };

    /// E is held down as part of a Win+E we swallowed (ignore auto-repeat, swallow its key-up).
    static HELD: AtomicBool = AtomicBool::new(false);

    fn pressed(vk: u16) -> bool {
        unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
    }

    fn open_rdx() {
        // Off the hook thread: hooks must return fast. A running window gets focused by the
        // single-instance plugin; otherwise this starts RDX Explorer.
        std::thread::spawn(|| {
            if let Ok(me) = std::env::current_exe() {
                let _ = std::process::Command::new(me).spawn();
            }
        });
    }

    unsafe extern "system" fn hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let k = unsafe { &*(lp as *const KBDLLHOOKSTRUCT) };
            let msg = wp as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if k.vkCode == b'E' as u32 && (k.flags & LLKHF_INJECTED) == 0 {
                if up && HELD.swap(false, Ordering::SeqCst) {
                    return 1;
                }
                let win = pressed(VK_LWIN) || pressed(VK_RWIN);
                let other = pressed(VK_CONTROL) || pressed(VK_MENU) || pressed(VK_SHIFT);
                if down && win && !other {
                    if !HELD.swap(true, Ordering::SeqCst) {
                        // A harmless unassigned key so releasing Win doesn't pop the Start menu.
                        unsafe {
                            keybd_event(0xE8, 0, 0, 0);
                            keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                        }
                        open_rdx();
                    }
                    return 1;
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) }
    }

    pub fn run() -> i32 {
        unsafe {
            let name: Vec<u16> = MUTEX.encode_utf16().collect();
            let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if m.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
                return 0;
            }
            if run_cmd().is_none() {
                return 0;
            }
            let h = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), GetModuleHandleW(std::ptr::null()), 0);
            if h.is_null() {
                return 1;
            }
            // Check every second whether the switch was turned off (or an update wants the exe).
            SetTimer(std::ptr::null_mut(), 0, 1000, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_TIMER && run_cmd().is_none() {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            UnhookWindowsHookEx(h);
        }
        0
    }
}

/// Entry point for `rdx-explorer.exe --win-e-agent`. Returns the process exit code.
pub fn run_agent() -> i32 {
    agent::run()
}
