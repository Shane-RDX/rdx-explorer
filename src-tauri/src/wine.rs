//! Win+E, the reliable way. Recent Windows 11 builds ignore the registry hand-over that
//! defexp.rs sets (the "This PC" opennewwindow verb), so Win+E kept opening File Explorer.
//!
//! When the Win+E switch is on, a tiny windowless copy of this exe (`--win-e-agent`) runs in the
//! background, started at sign-in from HKCU\...\Run. It watches the keyboard with a low-level
//! hook (the same way AutoHotkey does), swallows Win+E and opens RDX Explorer instead.
//!
//! - One agent at a time (named mutex).
//! - The agent quits by itself within a few seconds once the Run entry is removed (switch off,
//!   uninstall, `--unregister-default`), so turning it off never needs a sign-out.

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

/// Switch on: start at every sign-in, and start now.
pub fn enable(me: &str) -> std::io::Result<()> {
    let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN)?;
    k.set_value(RUN_NAME, &format!("\"{me}\" {ARG}"))?;
    ensure_running();
    Ok(())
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
            let name: Vec<u16> = "Local\\RDXExplorerWinEAgent\0".encode_utf16().collect();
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
            // Check every few seconds whether the switch was turned off.
            SetTimer(std::ptr::null_mut(), 0, 3000, None);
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
