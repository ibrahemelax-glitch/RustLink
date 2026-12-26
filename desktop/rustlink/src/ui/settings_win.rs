// SPDX-License-Identifier: GPL-3.0-or-later
//! On-demand Industrial Dark Rust Win32 Settings window (0 RAM when closed).

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};

use nectarlink_core::{DeviceId, LinkState};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
            EndPaint, InvalidateRect, PAINTSTRUCT, SRCCOPY, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassW,
            SW_SHOW, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WM_DESTROY, WM_ERASEBKGND,
            WM_LBUTTONUP, WM_PAINT, WNDCLASSW, WS_CAPTION, WS_MINIMIZEBOX, WS_SYSMENU, WS_VISIBLE,
        },
    },
    core::w,
};

use crate::{
    core_svc::{self, WM_APP_STATE},
    settings,
    ui::{mirror_win, qr_win, theme},
    win,
};

static OPEN_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_TAB: AtomicU8 = AtomicU8::new(0);

const WIN_W: i32 = 720;
const WIN_H: i32 = 500;
const SIDE_W: i32 = 176;

const TABS: &[&str] = &["Devices", "Sync", "Transfers", "Mirror", "System"];

pub fn open() {
    let existing = OPEN_HWND.load(Ordering::Acquire);
    if existing != 0 {
        // SAFETY: brings already-open Settings window to front.
        unsafe {
            let h = HWND(existing as *mut _);
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
            let _ = InvalidateRect(Some(h), None, false);
        }
        return;
    }
    // SAFETY: creates a crisp dark custom-painted Settings window on demand.
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let cls = w!("RustLink.Settings");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hIcon: win::icon::load_hicon(32),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            w!("Rust Link"),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE,
            200,
            120,
            WIN_W + 16,
            WIN_H + 39,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        win::apply_dark_title_bar(hwnd);
        OPEN_HWND.store(hwnd.0 as isize, Ordering::Release);
        core_svc::set_settings_hwnd(Some(hwnd));
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn close() {
    let raw = OPEN_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        // SAFETY: closes the open Settings window.
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut _));
        }
    }
}

fn tab_rect(i: usize) -> RECT {
    let y = 84 + i as i32 * 44;
    RECT { left: 12, top: y, right: SIDE_W - 12, bottom: y + 36 }
}

fn toggle_row_rect(i: usize) -> RECT {
    let y = 86 + i as i32 * 62;
    RECT { left: SIDE_W + 24, top: y, right: WIN_W - 28, bottom: y + 50 }
}

fn toggle_switch_rect(row: RECT) -> RECT {
    RECT { left: row.right - 64, top: row.top + 12, right: row.right - 16, bottom: row.top + 38 }
}

fn draw_toggle_row(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    i: usize,
    title: &str,
    sub: &str,
    on: bool,
    f_lbl: windows::Win32::Graphics::Gdi::HFONT,
    f_sub: windows::Win32::Graphics::Gdi::HFONT,
) {
    let r = toggle_row_rect(i);
    theme::round_box(hdc, r, 10, theme::SURFACE, theme::BORDER);
    theme::draw_text(
        hdc,
        title,
        RECT { left: r.left + 16, top: r.top + 6, right: r.right - 84, bottom: r.top + 27 },
        f_lbl,
        theme::TEXT,
        false,
    );
    theme::draw_text(
        hdc,
        sub,
        RECT { left: r.left + 16, top: r.top + 25, right: r.right - 84, bottom: r.top + 44 },
        f_sub,
        theme::MUTED,
        false,
    );
    theme::draw_toggle(hdc, toggle_switch_rect(r), on);
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let tab = ACTIVE_TAB.load(Ordering::Relaxed);
    let snap = core_svc::snapshot();
    let cfg = settings::get();

    // SAFETY: double-buffered GDI paint matching Industrial Dark Rust theme.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
        let old = SelectObject(mem, bmp.into());

        // Base + sidebar
        theme::fill_rect(mem, rc, theme::BG);
        theme::fill_rect(mem, RECT { left: 0, top: 0, right: SIDE_W, bottom: rc.bottom }, theme::SIDEBAR);
        theme::fill_rect(mem, RECT { left: SIDE_W, top: 0, right: SIDE_W + 1, bottom: rc.bottom }, theme::BORDER);

        let f_brand = theme::make_font(20, 700);
        let f_ver = theme::make_font(12, 600);
        let f_head = theme::make_font(22, 700);
        let f_lbl = theme::make_font(15, 600);
        let f_sub = theme::make_font(13, 400);
        let f_btn = theme::make_font(13, 600);

        // Brand mark
        theme::draw_text(
            mem,
            "RUST LINK",
            RECT { left: 20, top: 20, right: SIDE_W - 16, bottom: 46 },
            f_brand,
            theme::TEXT,
            false,
        );
        theme::draw_text(
            mem,
            "v0.1.0 · NATIVE",
            RECT { left: 20, top: 44, right: SIDE_W - 16, bottom: 62 },
            f_ver,
            theme::ACCENT_HOVER,
            false,
        );

        // Sidebar tabs
        for (i, label) in TABS.iter().enumerate() {
            let r = tab_rect(i);
            let active = i as u8 == tab;
            if active {
                theme::round_box(mem, r, 8, theme::SURFACE, theme::ACCENT);
                theme::fill_rect(mem, RECT { left: r.left, top: r.top + 8, right: r.left + 3, bottom: r.bottom - 8 }, theme::ACCENT);
            }
            theme::draw_text(
                mem,
                label,
                RECT { left: r.left + 16, top: r.top, right: r.right - 8, bottom: r.bottom },
                f_lbl,
                if active { theme::TEXT } else { theme::MUTED },
                false,
            );
        }

        // Bottom live status dot
        let dot_col = if snap.is_online() { theme::OK } else { theme::MUTED };
        theme::draw_dot(mem, 24, rc.bottom - 26, 4, dot_col);
        theme::draw_text(
            mem,
            if snap.is_online() { "Phone online" } else { "Standby" },
            RECT { left: 36, top: rc.bottom - 38, right: SIDE_W - 12, bottom: rc.bottom - 14 },
            f_sub,
            theme::MUTED,
            false,
        );

        // Page header
        let title = TABS.get(tab as usize).copied().unwrap_or("Rust Link");
        theme::draw_text(
            mem,
            title,
            RECT { left: SIDE_W + 24, top: 22, right: WIN_W - 28, bottom: 56 },
            f_head,
            theme::TEXT,
            false,
        );
        theme::draw_text(
            mem,
            &snap.status_summary(),
            RECT { left: SIDE_W + 24, top: 54, right: WIN_W - 28, bottom: 74 },
            f_sub,
            theme::MUTED,
            false,
        );

        match tab {
            0 => {
                // Devices tab
                let pair_btn = RECT { left: SIDE_W + 24, top: 92, right: SIDE_W + 178, bottom: 130 };
                let send_btn = RECT { left: SIDE_W + 190, top: 92, right: SIDE_W + 334, bottom: 130 };
                let mir_btn = RECT { left: SIDE_W + 346, top: 92, right: SIDE_W + 506, bottom: 130 };
                theme::round_box(mem, pair_btn, 8, theme::ACCENT, theme::ACCENT_HOVER);
                theme::draw_text(mem, "Pair Phone (QR)", pair_btn, f_btn, theme::TEXT, true);
                theme::round_box(mem, send_btn, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Send File(s)…", send_btn, f_btn, theme::TEXT, true);
                theme::round_box(mem, mir_btn, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Mirror Screen", mir_btn, f_btn, theme::TEXT, true);

                if snap.devices.is_empty() {
                    let empty = RECT { left: SIDE_W + 24, top: 152, right: WIN_W - 28, bottom: 260 };
                    theme::round_box(mem, empty, 10, theme::SURFACE, theme::BORDER);
                    theme::draw_text(
                        mem,
                        "No paired phones yet. Click \"Pair Phone (QR)\" and scan from Rust Link Android.",
                        RECT { left: empty.left + 16, top: empty.top, right: empty.right - 16, bottom: empty.bottom },
                        f_sub,
                        theme::MUTED,
                        true,
                    );
                } else {
                    for (i, d) in snap.devices.iter().take(4).enumerate() {
                        let y = 152 + i as i32 * 70;
                        let card = RECT { left: SIDE_W + 24, top: y, right: WIN_W - 28, bottom: y + 58 };
                        let online = matches!(d.link, LinkState::Online { .. });
                        theme::round_box(mem, card, 10, theme::SURFACE, if online { theme::ACCENT } else { theme::BORDER });
                        theme::draw_dot(mem, card.left + 20, card.top + 29, 5, if online { theme::OK } else { theme::MUTED });
                        theme::draw_text(
                            mem,
                            &d.name,
                            RECT { left: card.left + 36, top: card.top + 8, right: card.right - 110, bottom: card.top + 30 },
                            f_lbl,
                            theme::TEXT,
                            false,
                        );
                        let sub = d.model.clone().unwrap_or_else(|| if online { "Connected".into() } else { "Offline".into() });
                        theme::draw_text(
                            mem,
                            &sub,
                            RECT { left: card.left + 36, top: card.top + 30, right: card.right - 110, bottom: card.top + 50 },
                            f_sub,
                            theme::MUTED,
                            false,
                        );
                        let unpair_btn = RECT { left: card.right - 92, top: card.top + 14, right: card.right - 14, bottom: card.top + 44 };
                        theme::round_box(mem, unpair_btn, 7, theme::DANGER_BG, theme::ACCENT);
                        theme::draw_text(mem, "Unpair", unpair_btn, f_btn, theme::TEXT, true);
                    }
                }
            }
            1 => {
                // Sync tab
                draw_toggle_row(mem, 0, "Phone Notifications", "Show phone alerts as Windows toast notifications with reply actions", cfg.notifications_enabled, f_lbl, f_sub);
                draw_toggle_row(mem, 1, "Auto-Copy OTP Codes", "Automatically copy one-time verification codes to clipboard", cfg.auto_copy_otp, f_lbl, f_sub);
                draw_toggle_row(mem, 2, "Clipboard Sync", "Two-way clipboard text synchronization with your paired phone", cfg.clipboard_sync, f_lbl, f_sub);
                draw_toggle_row(mem, 3, "Clipboard Images", "Sync copied PNG and bitmap images across devices", cfg.clipboard_images, f_lbl, f_sub);
                draw_toggle_row(mem, 4, "Clipboard History & Passwords", "Store encrypted local history and allow private password sync", cfg.password_sync, f_lbl, f_sub);
            }
            2 => {
                // Transfers tab
                draw_toggle_row(mem, 0, "LocalSend Discovery", "Send and receive files over LAN with nearby LocalSend devices", cfg.localsend_enabled, f_lbl, f_sub);
                draw_toggle_row(mem, 1, "Explorer \"Send with Rust Link\"", "Show Send with Rust Link in File Explorer right-click menu", cfg.send_menu_enabled, f_lbl, f_sub);
                let dl_btn = RECT { left: SIDE_W + 24, top: 218, right: SIDE_W + 220, bottom: 256 };
                let ls_btn = RECT { left: SIDE_W + 234, top: 218, right: SIDE_W + 410, bottom: 256 };
                theme::round_box(mem, dl_btn, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Open Downloads Folder", dl_btn, f_btn, theme::TEXT, true);
                theme::round_box(mem, ls_btn, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Refresh LocalSend", ls_btn, f_btn, theme::TEXT, true);

                let dl_path = cfg.resolved_download_dir(&core_svc::get().data_dir);
                theme::draw_text(
                    mem,
                    &format!("Save folder: {}", dl_path.display()),
                    RECT { left: SIDE_W + 24, top: 274, right: WIN_W - 28, bottom: 298 },
                    f_sub,
                    theme::MUTED,
                    false,
                );
                theme::draw_text(
                    mem,
                    &format!("Nearby LocalSend peers: {}", snap.localsend_peers.len()),
                    RECT { left: SIDE_W + 24, top: 300, right: WIN_W - 28, bottom: 324 },
                    f_sub,
                    theme::TEXT,
                    false,
                );
            }
            3 => {
                // Mirror tab
                draw_toggle_row(mem, 0, "Mirror Audio", "Stream phone audio to PC speakers while mirror window is open", cfg.mirror_audio, f_lbl, f_sub);
                draw_toggle_row(mem, 1, "Keep Phone Awake", "Prevent the phone screen from locking during active mirroring", cfg.mirror_stay_awake, f_lbl, f_sub);
                draw_toggle_row(mem, 2, "HEVC (H.265) Hardware Decode", "Use Intel UHD hardware H.265 when available (off = force H.264)", cfg.mirror_hevc, f_lbl, f_sub);
                let qual_lbl = match cfg.mirror_max_size {
                    ..=960 => "Quality: Low (960px · 2 Mbps)",
                    961..=1280 => "Quality: Smooth (1280px · 3 Mbps)",
                    1281..=1920 => "Quality: Balanced (1920px · 6 Mbps)",
                    _ => "Quality: Sharp (2560px · 12 Mbps)",
                };
                let q_btn = RECT { left: SIDE_W + 24, top: 280, right: SIDE_W + 330, bottom: 320 };
                theme::round_box(mem, q_btn, 8, theme::ELEVATED, theme::ACCENT);
                theme::draw_text(mem, qual_lbl, q_btn, f_btn, theme::TEXT, true);

                let fps_lbl = format!("Max FPS: {} (click to toggle 30/60)", cfg.mirror_fps);
                let fps_btn = RECT { left: SIDE_W + 24, top: 332, right: SIDE_W + 330, bottom: 372 };
                theme::round_box(mem, fps_btn, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, &fps_lbl, fps_btn, f_btn, theme::TEXT, true);

                let hw_hevc = win::h264::Decoder::supports_hardware("h265");
                theme::draw_text(
                    mem,
                    &format!(
                        "Renderer: D3D11 SwapChain GPU (H.264: yes · HEVC HW: {})",
                        if hw_hevc { "yes" } else { "no" }
                    ),
                    RECT { left: SIDE_W + 24, top: 392, right: WIN_W - 28, bottom: 416 },
                    f_sub,
                    theme::MUTED,
                    false,
                );
                theme::draw_text(
                    mem,
                    "Right-click inside the mirror window sends Android Back.",
                    RECT { left: SIDE_W + 24, top: 416, right: WIN_W - 28, bottom: 440 },
                    f_sub,
                    theme::MUTED,
                    false,
                );
            }
            4 => {
                // System tab
                draw_toggle_row(mem, 0, "Start with Windows", "Launch Rust Link silently in the system tray at sign-in", cfg.autostart, f_lbl, f_sub);
                let info_card = RECT { left: SIDE_W + 24, top: 162, right: WIN_W - 28, bottom: 292 };
                theme::round_box(mem, info_card, 10, theme::SURFACE, theme::BORDER);
                theme::draw_text(
                    mem,
                    &format!("PC Name: {}", cfg.device_name),
                    RECT { left: info_card.left + 16, top: info_card.top + 16, right: info_card.right - 16, bottom: info_card.top + 38 },
                    f_lbl,
                    theme::TEXT,
                    false,
                );
                theme::draw_text(
                    mem,
                    &format!("Data folder: {}", core_svc::get().data_dir.display()),
                    RECT { left: info_card.left + 16, top: info_card.top + 48, right: info_card.right - 16, bottom: info_card.top + 70 },
                    f_sub,
                    theme::MUTED,
                    false,
                );
                theme::draw_text(
                    mem,
                    "Engine: Pure Rust + Win32 + Direct3D 11 (Zero Qt / QML / C++)",
                    RECT { left: info_card.left + 16, top: info_card.top + 76, right: info_card.right - 16, bottom: info_card.top + 98 },
                    f_sub,
                    theme::MUTED,
                    false,
                );
                theme::draw_text(
                    mem,
                    "License: GPL-3.0-or-later (core MPL-2.0)",
                    RECT { left: info_card.left + 16, top: info_card.top + 100, right: info_card.right - 16, bottom: info_card.top + 120 },
                    f_sub,
                    theme::MUTED,
                    false,
                );
                let open_cfg = RECT { left: SIDE_W + 24, top: 312, right: SIDE_W + 230, bottom: 350 };
                theme::round_box(mem, open_cfg, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Open Config Folder", open_cfg, f_btn, theme::TEXT, true);
            }
            _ => {}
        }

        let _ = BitBlt(hdc, 0, 0, rc.right, rc.bottom, Some(mem), 0, 0, SRCCOPY);
        for f in [f_brand, f_ver, f_head, f_lbl, f_sub, f_btn] {
            let _ = DeleteObject(f.into());
        }
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn on_click(hwnd: HWND, x: i32, y: i32) {
    // Sidebar tab hits
    for i in 0..TABS.len() {
        if theme::pt_in(tab_rect(i), x, y) {
            ACTIVE_TAB.store(i as u8, Ordering::Relaxed);
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            return;
        }
    }

    let tab = ACTIVE_TAB.load(Ordering::Relaxed);
    let data_dir = core_svc::get().data_dir.clone();
    let snap = core_svc::snapshot();

    match tab {
        0 => {
            let pair_btn = RECT { left: SIDE_W + 24, top: 92, right: SIDE_W + 178, bottom: 130 };
            let send_btn = RECT { left: SIDE_W + 190, top: 92, right: SIDE_W + 334, bottom: 130 };
            let mir_btn = RECT { left: SIDE_W + 346, top: 92, right: SIDE_W + 506, bottom: 130 };
            if theme::pt_in(pair_btn, x, y) {
                qr_win::open();
            } else if theme::pt_in(send_btn, x, y) {
                let files = win::pick_files(hwnd, "Send files to phone");
                if !files.is_empty() {
                    core_svc::send_files(None, files);
                }
            } else if theme::pt_in(mir_btn, x, y) {
                if let Some(dev) = snap.primary_online() {
                    mirror_win::open(dev.id, &dev.name);
                }
            } else {
                let to_unpair: Option<DeviceId> = snap.devices.iter().take(4).enumerate().find_map(|(i, d)| {
                    let top = 152 + i as i32 * 70;
                    let card_right = WIN_W - 28;
                    let unpair_btn = RECT { left: card_right - 92, top: top + 14, right: card_right - 14, bottom: top + 44 };
                    theme::pt_in(unpair_btn, x, y).then_some(d.id)
                });
                if let Some(id) = to_unpair {
                    core_svc::unpair_device(id);
                }
            }
        }
        1 => {
            for i in 0..5 {
                if theme::pt_in(toggle_row_rect(i), x, y) {
                    let next = settings::update(&data_dir, |s| match i {
                        0 => s.notifications_enabled = !s.notifications_enabled,
                        1 => s.auto_copy_otp = !s.auto_copy_otp,
                        2 => s.clipboard_sync = !s.clipboard_sync,
                        3 => s.clipboard_images = !s.clipboard_images,
                        4 => {
                            let val = !s.password_sync;
                            s.password_sync = val;
                            s.clipboard_history = val;
                        }
                        _ => {}
                    });
                    core_svc::apply_settings(&next);
                    break;
                }
            }
        }
        2 => {
            if theme::pt_in(toggle_row_rect(0), x, y) {
                let next = settings::update(&data_dir, |s| s.localsend_enabled = !s.localsend_enabled);
                core_svc::apply_settings(&next);
            } else if theme::pt_in(toggle_row_rect(1), x, y) {
                let next = settings::update(&data_dir, |s| s.send_menu_enabled = !s.send_menu_enabled);
                core_svc::apply_settings(&next);
            } else if theme::pt_in(RECT { left: SIDE_W + 24, top: 218, right: SIDE_W + 220, bottom: 256 }, x, y) {
                win::open_folder(&settings::get().resolved_download_dir(&data_dir));
            } else if theme::pt_in(RECT { left: SIDE_W + 234, top: 218, right: SIDE_W + 410, bottom: 256 }, x, y) {
                core_svc::refresh_localsend();
            }
        }
        3 => {
            if theme::pt_in(toggle_row_rect(0), x, y) {
                let next = settings::update(&data_dir, |s| s.mirror_audio = !s.mirror_audio);
                core_svc::apply_settings(&next);
            } else if theme::pt_in(toggle_row_rect(1), x, y) {
                let next = settings::update(&data_dir, |s| s.mirror_stay_awake = !s.mirror_stay_awake);
                core_svc::apply_settings(&next);
            } else if theme::pt_in(toggle_row_rect(2), x, y) {
                let next = settings::update(&data_dir, |s| s.mirror_hevc = !s.mirror_hevc);
                core_svc::apply_settings(&next);
            } else if theme::pt_in(RECT { left: SIDE_W + 24, top: 280, right: SIDE_W + 330, bottom: 320 }, x, y) {
                let next = settings::update(&data_dir, |s| {
                    match s.mirror_max_size {
                        ..=960 => { s.mirror_max_size = 1280; s.mirror_bitrate = 3_000_000; }
                        961..=1280 => { s.mirror_max_size = 1920; s.mirror_bitrate = 6_000_000; }
                        1281..=1920 => { s.mirror_max_size = 2560; s.mirror_bitrate = 12_000_000; }
                        _ => { s.mirror_max_size = 960; s.mirror_bitrate = 2_000_000; }
                    }
                });
                core_svc::apply_settings(&next);
            } else if theme::pt_in(RECT { left: SIDE_W + 24, top: 332, right: SIDE_W + 330, bottom: 372 }, x, y) {
                let next = settings::update(&data_dir, |s| {
                    s.mirror_fps = if s.mirror_fps >= 60 { 30 } else { 60 };
                });
                core_svc::apply_settings(&next);
            }
        }
        4 => {
            if theme::pt_in(toggle_row_rect(0), x, y) {
                let next = settings::update(&data_dir, |s| s.autostart = !s.autostart);
                core_svc::apply_settings(&next);
            } else if theme::pt_in(RECT { left: SIDE_W + 24, top: 312, right: SIDE_W + 230, bottom: 350 }, x, y) {
                win::open_folder(&data_dir);
            }
        }
        _ => {}
    }
    unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_STATE => {
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            on_click(hwnd, x, y);
            LRESULT(0)
        }
        WM_DESTROY => {
            OPEN_HWND.store(0, Ordering::Release);
            core_svc::set_settings_hwnd(None);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
