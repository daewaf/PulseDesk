use crate::platform::wide;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::*,
    UI::{Shell::*, WindowsAndMessaging::*},
};
pub const TITLE: &str = "PulseDesk  ·  代理客户端";
const NOTIFY: u32 = WM_APP + 317;
pub fn message(t: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(t).as_ptr(),
            wide(TITLE).as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}
pub fn restore_window() {
    unsafe {
        let h = FindWindowW(null(), wide(TITLE).as_ptr());
        if !h.is_null() {
            ShowWindow(h, SW_RESTORE);
            SetForegroundWindow(h);
        }
    }
}
unsafe extern "system" fn handle(
    h: HWND,
    m: u32,
    w: usize,
    l: isize,
    _id: usize,
    _data: usize,
) -> isize {
    if m == NOTIFY && matches!(l as u32, WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONUP) {
        ShowWindow(h, SW_RESTORE);
        SetForegroundWindow(h);
        return 0;
    }
    DefSubclassProc(h, m, w, l)
}
pub struct Tray(NOTIFYICONDATAW);
impl Tray {
    pub fn add(hwnd: isize) -> Option<Self> {
        unsafe {
            let h = hwnd as HWND;
            let mut item: NOTIFYICONDATAW = std::mem::zeroed();
            item.hWnd = h;
            item.cbSize = std::mem::size_of_val(&item) as u32;
            item.uID = 1;
            item.uCallbackMessage = NOTIFY;
            item.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            item.hIcon = SendMessageW(h, WM_GETICON, ICON_SMALL as usize, 0) as HICON;
            if item.hIcon.is_null() {
                item.hIcon = LoadIconW(null_mut(), IDI_APPLICATION)
            }
            let tip = wide("PulseDesk · 点击打开");
            item.szTip[..tip.len()].copy_from_slice(&tip);
            if SetWindowSubclass(h, Some(handle), 101, 0) == 0 {
                return None;
            }
            if Shell_NotifyIconW(NIM_ADD, &item) == 0 {
                RemoveWindowSubclass(h, Some(handle), 101);
                return None;
            }
            Some(Self(item))
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.0);
            RemoveWindowSubclass(self.0.hWnd, Some(handle), 101);
        }
    }
}
