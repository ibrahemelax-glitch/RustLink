// SPDX-License-Identifier: GPL-3.0-or-later
//! On-demand Industrial Dark Rust Win32 QR pairing window (0 RAM when closed).

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicIsize, Ordering};

use qrcode::{Color, EcLevel, QrCode};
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
            WM_LBUTTONUP, WM_PAINT, WNDCLASSW, WS_CAPTION, WS_SYSMENU, WS_VISIBLE,
        },
    },
    core::w,
};

use crate::{
    core_svc::{self, PairingUiState, WM_APP_PAIRING},
    ui::theme,
    win,
};

static OPEN_HWND: AtomicIsize = AtomicIsize::new(0);

const WIN_W: i32 = 380;
const WIN_H: i32 = 470;
const BTN_PRIMARY: RECT = RECT { left: 32, top: 398, right: 182, bottom: 436 };
const BTN_SECONDARY: RECT = RECT { left: 198, top: 398, right: 348, bottom: 436 };
const BTN_CENTER: RECT = RECT { left: 100, top: 398, right: 280, bottom: 436 };

pub fn open() {
    let existing = OPEN_HWND.load(Ordering::Acquire);
    if existing != 0 {
        // SAFETY: brings already-open QR window to foreground.
        unsafe {
            let h = HWND(existing as *mut _);
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        return;
    }
    core_svc::start_pairing_qr();
    // SAFETY: creates a crisp non-resizable dark Win32 window on demand.
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let cls = w!("RustLink.PairQr");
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
            w!("Pair Phone — Rust Link"),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            260,
            140,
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
        core_svc::set_qr_hwnd(Some(hwnd));
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn close() {
    let raw = OPEN_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        // SAFETY: closes the open pairing window.
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut _));
        }
    }
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: double-buffered GDI paint matching the Industrial Dark Rust theme.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
        let old = SelectObject(mem, bmp.into());

        theme::fill_rect(mem, rc, theme::BG);

        let f_title = theme::make_font(22, 700);
        let f_body = theme::make_font(15, 400);
        let f_btn = theme::make_font(14, 600);
        let f_code = theme::make_font(38, 700);

        theme::draw_text(
            mem,
            "Pair Android Phone",
            RECT { left: 28, top: 20, right: rc.right - 28, bottom: 52 },
            f_title,
            theme::TEXT,
            false,
        );
        theme::draw_text(
            mem,
            "Open Rust Link on your phone and scan this code.",
            RECT { left: 28, top: 52, right: rc.right - 28, bottom: 76 },
            f_body,
            theme::MUTED,
            false,
        );

        let state = core_svc::snapshot().pairing.unwrap_or(PairingUiState::Idle);
        match state {
            PairingUiState::ShowingQr { uri } => {
                let card = RECT { left: 50, top: 94, right: 330, bottom: 374 };
                theme::round_box(mem, card, 16, theme::rgb(255, 255, 255), theme::ACCENT);
                if let Ok(code) = QrCode::with_error_correction_level(uri.as_bytes(), EcLevel::M) {
                    let dim = code.width() as i32;
                    let pad = 18;
                    let avail = (card.right - card.left) - pad * 2;
                    let cell = (avail / dim).max(2);
                    let total = cell * dim;
                    let ox = card.left + (card.right - card.left - total) / 2;
                    let oy = card.top + (card.bottom - card.top - total) / 2;
                    let colors = code.to_colors();
                    for y in 0..dim {
                        for x in 0..dim {
                            if colors[(y * dim + x) as usize] == Color::Dark {
                                theme::fill_rect(
                                    mem,
                                    RECT {
                                        left: ox + x * cell,
                                        top: oy + y * cell,
                                        right: ox + (x + 1) * cell,
                                        bottom: oy + (y + 1) * cell,
                                    },
                                    theme::rgb(16, 16, 20),
                                );
                            }
                        }
                    }
                }
                theme::round_box(mem, BTN_CENTER, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Cancel", BTN_CENTER, f_btn, theme::TEXT, true);
            }
            PairingUiState::ConfirmSas { code, .. } => {
                let card = RECT { left: 32, top: 120, right: 348, bottom: 310 };
                theme::round_box(mem, card, 14, theme::SURFACE, theme::ACCENT);
                theme::draw_text(
                    mem,
                    "Verify matching code",
                    RECT { left: 44, top: 148, right: 336, bottom: 178 },
                    f_body,
                    theme::MUTED,
                    true,
                );
                theme::draw_text(
                    mem,
                    &code,
                    RECT { left: 44, top: 186, right: 336, bottom: 248 },
                    f_code,
                    theme::TEXT,
                    true,
                );
                theme::draw_text(
                    mem,
                    "Confirm the phone shows these digits.",
                    RECT { left: 44, top: 258, right: 336, bottom: 288 },
                    f_body,
                    theme::MUTED,
                    true,
                );
                theme::round_box(mem, BTN_PRIMARY, 8, theme::ACCENT, theme::ACCENT_HOVER);
                theme::draw_text(mem, "Match & Pair", BTN_PRIMARY, f_btn, theme::TEXT, true);
                theme::round_box(mem, BTN_SECONDARY, 8, theme::DANGER_BG, theme::ACCENT);
                theme::draw_text(mem, "Reject", BTN_SECONDARY, f_btn, theme::TEXT, true);
            }
            PairingUiState::Paired { name } => {
                let card = RECT { left: 32, top: 130, right: 348, bottom: 300 };
                theme::round_box(mem, card, 14, theme::SURFACE, theme::OK);
                theme::draw_text(
                    mem,
                    "Paired successfully",
                    RECT { left: 44, top: 172, right: 336, bottom: 210 },
                    f_title,
                    theme::OK,
                    true,
                );
                theme::draw_text(
                    mem,
                    &name,
                    RECT { left: 44, top: 220, right: 336, bottom: 256 },
                    f_body,
                    theme::TEXT,
                    true,
                );
                theme::round_box(mem, BTN_CENTER, 8, theme::ACCENT, theme::ACCENT_HOVER);
                theme::draw_text(mem, "Done", BTN_CENTER, f_btn, theme::TEXT, true);
            }
            PairingUiState::Failed { message } => {
                let card = RECT { left: 32, top: 130, right: 348, bottom: 300 };
                theme::round_box(mem, card, 14, theme::DANGER_BG, theme::ACCENT);
                theme::draw_text(
                    mem,
                    "Pairing failed",
                    RECT { left: 44, top: 162, right: 336, bottom: 196 },
                    f_title,
                    theme::ACCENT_HOVER,
                    true,
                );
                theme::draw_text_wrap(
                    mem,
                    &message,
                    RECT { left: 52, top: 208, right: 328, bottom: 278 },
                    f_body,
                    theme::TEXT,
                );
                theme::round_box(mem, BTN_PRIMARY, 8, theme::ACCENT, theme::ACCENT_HOVER);
                theme::draw_text(mem, "Try Again", BTN_PRIMARY, f_btn, theme::TEXT, true);
                theme::round_box(mem, BTN_SECONDARY, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Close", BTN_SECONDARY, f_btn, theme::TEXT, true);
            }
            PairingUiState::Idle => {
                theme::draw_text(
                    mem,
                    "Generating pairing code…",
                    RECT { left: 32, top: 210, right: 348, bottom: 246 },
                    f_body,
                    theme::MUTED,
                    true,
                );
                theme::round_box(mem, BTN_CENTER, 8, theme::ELEVATED, theme::BORDER);
                theme::draw_text(mem, "Close", BTN_CENTER, f_btn, theme::TEXT, true);
            }
        }

        let _ = BitBlt(hdc, 0, 0, rc.right, rc.bottom, Some(mem), 0, 0, SRCCOPY);
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(f_title.into());
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(f_body.into());
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(f_btn.into());
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(f_code.into());
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn on_click(hwnd: HWND, x: i32, y: i32) {
    let state = core_svc::snapshot().pairing.unwrap_or(PairingUiState::Idle);
    match state {
        PairingUiState::ShowingQr { .. } | PairingUiState::Idle => {
            if theme::pt_in(BTN_CENTER, x, y) {
                core_svc::cancel_pairing();
                close();
            }
        }
        PairingUiState::ConfirmSas { .. } => {
            if theme::pt_in(BTN_PRIMARY, x, y) {
                core_svc::confirm_pairing(true);
            } else if theme::pt_in(BTN_SECONDARY, x, y) {
                core_svc::confirm_pairing(false);
                close();
            }
        }
        PairingUiState::Paired { .. } => {
            if theme::pt_in(BTN_CENTER, x, y) {
                close();
            }
        }
        PairingUiState::Failed { .. } => {
            if theme::pt_in(BTN_PRIMARY, x, y) {
                core_svc::start_pairing_qr();
                // SAFETY: repaint while waiting for new URI.
                unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            } else if theme::pt_in(BTN_SECONDARY, x, y) {
                close();
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_PAIRING => {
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
            core_svc::set_qr_hwnd(None);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
