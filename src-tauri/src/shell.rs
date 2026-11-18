//! Native Windows shell integration: the real right-click menu, Properties,
//! network shares and the Map/Disconnect network drive dialogs.
//! Everything here must run on the window's UI thread.

use std::cell::RefCell;
use windows::core::{Interface, HSTRING, PCSTR, PCWSTR, PSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DefSubclassProc, ILFindLastID, IContextMenu, IContextMenu2, IContextMenu3, IShellFolder,
    RemoveWindowSubclass, SHBindToParent, SHObjectProperties, SHParseDisplayName, SetWindowSubclass,
    CMF_CANRENAME, CMF_EXPLORE, CMF_NORMAL, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, CMIC_MASK_PTINVOKE,
    GCS_VERBW, SHOP_FILEPATH,
};

const CMIC_MASK_UNICODE: u32 = 0x0000_4000;
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenuEx, SW_SHOWNORMAL,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
};

thread_local! {
    static ACTIVE: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
}

/// Forwards owner-draw / submenu messages so "Open with", "Send to" etc. fill in.
unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        let handled = ACTIVE.with(|a| {
            let a = a.borrow();
            let cm = a.as_ref()?;
            if let Ok(cm3) = cm.cast::<IContextMenu3>() {
                let mut res = LRESULT(0);
                if unsafe { cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut res)) }.is_ok() {
                    return Some(res);
                }
            } else if let Ok(cm2) = cm.cast::<IContextMenu2>() {
                if unsafe { cm2.HandleMenuMsg(msg, wp, lp) }.is_ok() {
                    return Some(LRESULT(0));
                }
            }
            None
        });
        if let Some(r) = handled {
            return r;
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

struct Pidls(Vec<*mut ITEMIDLIST>);
impl Drop for Pidls {
    fn drop(&mut self) {
        for p in &self.0 {
            unsafe { CoTaskMemFree(Some(*p as *const _)) };
        }
    }
}

fn parse(path: &str) -> windows::core::Result<*mut ITEMIDLIST> {
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    unsafe { SHParseDisplayName(&HSTRING::from(path), None, &mut pidl, 0, None)? };
    Ok(pidl)
}

/// Shows the standard Explorer context menu at the cursor.
/// `paths` are items in one folder; `background` = the folder's own empty-space menu.
/// Returns the verb that was chosen, if any (e.g. "rename", "delete", "open").
pub fn context_menu(hwnd: HWND, paths: &[String], background: bool) -> windows::core::Result<Option<String>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let pidls = Pidls(paths.iter().map(|p| parse(p)).collect::<windows::core::Result<_>>()?);
        if pidls.0.is_empty() {
            return Ok(None);
        }
        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
        let parent: IShellFolder = SHBindToParent(pidls.0[0], Some(&mut child))?;
        let cm: IContextMenu = if background {
            let folder: IShellFolder = parent.BindToObject(child, None)?;
            folder.CreateViewObject(hwnd)?
        } else {
            let children: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|&p| ILFindLastID(p) as *const _).collect();
            parent.GetUIObjectOf(hwnd, &children, None)?
        };

        let menu = CreatePopupMenu()?;
        cm.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL | CMF_EXPLORE | CMF_CANRENAME).ok()?;

        ACTIVE.with(|a| *a.borrow_mut() = Some(cm.clone()));
        let _ = SetWindowSubclass(hwnd, Some(subclass_proc), 0xD1CE, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, pt.x, pt.y, hwnd, None);
        let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), 0xD1CE);
        ACTIVE.with(|a| *a.borrow_mut() = None);

        let mut verb = None;
        if cmd.0 > 0 {
            let offset = (cmd.0 - 1) as usize;
            let mut buf = [0u16; 128];
            if cm.GetCommandString(offset, GCS_VERBW, None, PSTR(buf.as_mut_ptr() as *mut u8), buf.len() as u32).is_ok() {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
                verb = Some(String::from_utf16_lossy(&buf[..end]).to_lowercase());
            }
            // Explorer-only verbs we handle ourselves in the app.
            if verb.as_deref() != Some("rename") {
                let info = CMINVOKECOMMANDINFOEX {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                    hwnd,
                    lpVerb: PCSTR(offset as *const u8),
                    lpVerbW: PCWSTR(offset as *const u16),
                    nShow: SW_SHOWNORMAL.0,
                    ptInvoke: pt,
                    ..Default::default()
                };
                let _ = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
            }
            if verb.is_none() {
                verb = Some(String::new());
            }
        }
        let _ = DestroyMenu(menu);
        Ok(verb)
    }
}

/// Starts a real Windows drag of `paths` (items in one folder), the same way File Explorer does,
/// so they can be dropped on any app: SolidWorks, WhatsApp, Outlook, the desktop, Explorer.
/// Blocks (pumping messages) until the drop or cancel. Returns the drop effect, 0 if cancelled.
pub fn drag_out(hwnd: HWND, paths: &[String]) -> windows::core::Result<u32> {
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{IDropSource, OleInitialize, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows::Win32::UI::Shell::SHDoDragDrop;
    unsafe {
        let _ = OleInitialize(None);
        let pidls = Pidls(paths.iter().map(|p| parse(p)).collect::<windows::core::Result<_>>()?);
        if pidls.0.is_empty() {
            return Ok(0);
        }
        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
        let parent: IShellFolder = SHBindToParent(pidls.0[0], Some(&mut child))?;
        let children: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|&p| ILFindLastID(p) as *const _).collect();
        let data: IDataObject = parent.GetUIObjectOf(hwnd, &children, None)?;
        let effect = SHDoDragDrop(Some(hwnd), &data, None::<&IDropSource>, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK)?;
        Ok(effect.0)
    }
}

/// Opens the standard Windows Properties dialog for a file or folder.
pub fn properties(hwnd: HWND, path: &str) -> bool {
    unsafe { SHObjectProperties(Some(hwnd), SHOP_FILEPATH, &HSTRING::from(path), PCWSTR::null()).as_bool() }
}
