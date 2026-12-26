// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust Win32 system tray icon and popup control menu.

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, GetCursorPos, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
                PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
                TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu, WINDOW_EX_STYLE,
                WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_USER, WNDCLASSW,
                WS_OVERLAPPEDWINDOW,
            },
        },
    },
    core::{PCWSTR, w},
};

use crate::{
    core_svc::{self, WM_APP_LAUNCH, WM_APP_STATE},
    settings,
    ui::{mirror_win, qr_win, settings_win},
    win,
};

const WM_TRAY: u32 = WM_USER + 1;
const ID_TRAY_ICON: u32 = 1;

const CMD_OPEN_MIRROR: u32 = 1001;
const CMD_SEND_FILE: u32 = 1002;
const CMD_PAIR_QR: u32 = 1003;
const CMD_TOGGLE_CLIP: u32 = 1004;
const CMD_TOGGLE_NOTIF: u32 = 1005;
const CMD_TOGGLE_OTP: u32 = 1006;
const CMD_TOGGLE_LOCALSEND: u32 = 1007;
const CMD_OPEN_DOWNLOADS: u32 = 1008;
const CMD_SETTINGS: u32 = 1009;
const CMD_QUIT: u32 = 1010;

static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static TRAY_ADDED: AtomicBool = AtomicBool::new(false);

pub fn create() -> windows::core::Result<HWND> {
    // SAFETY: registers hidden message-only-capable top-level window for Shell_NotifyIconW & broadcasts.
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let cls = w!("RustLink.TrayWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED_MSG.store(msg, Ordering::Relaxed);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            w!("Rust Link Tray"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        core_svc::set_tray_hwnd(hwnd);
        add_or_update_icon(hwnd, false);
        Ok(hwnd)
    }
}

pub fn remove(hwnd: HWND) {
    if !TRAY_ADDED.swap(false, Ordering::AcqRel) {
        return;
    }
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ID_TRAY_ICON,
        ..Default::default()
    };
    // SAFETY: removes the icon owned by `hwnd`.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn add_or_update_icon(hwnd: HWND, modify_only: bool) {
    let snap = core_svc::snapshot();
    let tip_text = format!("Rust Link — {}", snap.status_summary());
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ID_TRAY_ICON,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: win::icon::load_hicon(32),
        ..Default::default()
    };
    let wide: Vec<u16> = tip_text.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..wide.len()].copy_from_slice(&wide);

    // SAFETY: Shell_NotifyIconW copies the struct synchronously.
    unsafe {
        if modify_only && TRAY_ADDED.load(Ordering::Acquire) {
            if !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            }
        } else if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            TRAY_ADDED.store(true, Ordering::Release);
        }
    }
}

fn show_menu(hwnd: HWND) {
    let snap = core_svc::snapshot();
    let cfg = settings::get();
    let online_dev = snap.primary_online().filter(|d| matches!(d.link, nectarlink_core::LinkState::Online { .. }));
    let mirror_active = snap.mirroring_device.is_some();

    // SAFETY: builds and tracks a native Win32 popup menu anchored at the cursor.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let header = win::to_wide(&format!("Rust Link · {}", snap.status_summary()));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(header.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let mirror_lbl = if mirror_active { w!("Stop Phone Mirror") } else { w!("Mirror Phone Screen") };
        let mirror_flags = if online_dev.is_some() || mirror_active { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, mirror_flags, CMD_OPEN_MIRROR as usize, mirror_lbl);

        let send_flags = if online_dev.is_some() { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, send_flags, CMD_SEND_FILE as usize, w!("Send File(s)…"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_PAIR_QR as usize, w!("Pair Phone (QR)…"));

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let flag = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, flag(cfg.clipboard_sync), CMD_TOGGLE_CLIP as usize, w!("Clipboard Sync"));
        let _ = AppendMenuW(menu, flag(cfg.notifications_enabled), CMD_TOGGLE_NOTIF as usize, w!("Phone Notifications"));
        let _ = AppendMenuW(menu, flag(cfg.auto_copy_otp), CMD_TOGGLE_OTP as usize, w!("Auto-Copy OTP Codes"));
        let _ = AppendMenuW(menu, flag(cfg.localsend_enabled), CMD_TOGGLE_LOCALSEND as usize, w!("LocalSend Discovery"));

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_DOWNLOADS as usize, w!("Open Downloads Folder"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS as usize, w!("Settings…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, w!("Quit Rust Link"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(menu);
        handle_command(hwnd, cmd);
    }
}

fn handle_command(hwnd: HWND, cmd: u32) {
    let data_dir = core_svc::get().data_dir.clone();
    match cmd {
        CMD_OPEN_MIRROR => {
            if let Some(dev) = core_svc::snapshot().mirroring_device {
                mirror_win::close();
                core_svc::stop_mirror(dev);
            } else if let Some(dev) = core_svc::snapshot().primary_online() {
                mirror_win::open(dev.id, &dev.name);
            }
        }
        CMD_SEND_FILE => {
            let files = win::pick_files(hwnd, "Send files to phone");
            if !files.is_empty() {
                core_svc::send_files(None, files);
            }
        }
        CMD_PAIR_QR => qr_win::open(),
        CMD_TOGGLE_CLIP => {
            let next = settings::update(&data_dir, |s| s.clipboard_sync = !s.clipboard_sync);
            core_svc::apply_settings(&next);
        }
        CMD_TOGGLE_NOTIF => {
            let next = settings::update(&data_dir, |s| s.notifications_enabled = !s.notifications_enabled);
            core_svc::apply_settings(&next);
        }
        CMD_TOGGLE_OTP => {
            let next = settings::update(&data_dir, |s| s.auto_copy_otp = !s.auto_copy_otp);
            core_svc::apply_settings(&next);
        }
        CMD_TOGGLE_LOCALSEND => {
            let next = settings::update(&data_dir, |s| s.localsend_enabled = !s.localsend_enabled);
            core_svc::apply_settings(&next);
        }
        CMD_OPEN_DOWNLOADS => {
            let dir = settings::get().resolved_download_dir(&data_dir);
            win::open_folder(&dir);
        }
        CMD_SETTINGS => settings_win::open(),
        CMD_QUIT => {
            mirror_win::close();
            qr_win::close();
            settings_win::close();
            remove(hwnd);
            // SAFETY: destroys tray window and exits message loop.
            unsafe {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let tb = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if tb != 0 && msg == tb {
        TRAY_ADDED.store(false, Ordering::Release);
        add_or_update_icon(hwnd, false);
        return LRESULT(0);
    }
    match msg {
        WM_APP_STATE => {
            add_or_update_icon(hwnd, true);
            LRESULT(0)
        }
        WM_APP_LAUNCH => {
            crate::drain_launch_request(&core_svc::get().data_dir);
            LRESULT(0)
        }
        WM_TRAY => {
            let event = (lparam.0 as u32) & 0xFFFF;
            if event == WM_RBUTTONUP {
                show_menu(hwnd);
            } else if event == WM_LBUTTONDBLCLK {
                settings_win::open();
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            handle_command(hwnd, (wparam.0 as u32) & 0xFFFF);
            LRESULT(0)
        }
        WM_DESTROY => {
            remove(hwnd);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
