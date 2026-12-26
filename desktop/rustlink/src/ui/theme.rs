// SPDX-License-Identifier: GPL-3.0-or-later
//! Industrial Dark Rust palette & lightweight double-buffered GDI draw primitives.

#![allow(unsafe_code)]

use windows::{
    Win32::{
        Foundation::{COLORREF, RECT},
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW,
            Ellipse, FillRect, HFONT, PS_SOLID, RoundRect, SelectObject, SetBkMode, SetTextColor,
            TRANSPARENT, DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HDC,
            DT_CENTER,
        },
    },
    core::w,
};

/// RGB -> Win32 COLORREF (0x00BBGGRR).
pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

pub const BG: COLORREF = rgb(0x11, 0x11, 0x13);
pub const SIDEBAR: COLORREF = rgb(0x0D, 0x0D, 0x10);
pub const SURFACE: COLORREF = rgb(0x18, 0x18, 0x1B);
pub const ELEVATED: COLORREF = rgb(0x22, 0x22, 0x27);
pub const BORDER: COLORREF = rgb(0x2E, 0x2E, 0x35);
pub const ACCENT: COLORREF = rgb(0xCE, 0x42, 0x2B);
pub const ACCENT_HOVER: COLORREF = rgb(0xE0, 0x56, 0x3E);
pub const TEXT: COLORREF = rgb(0xEC, 0xEC, 0xF0);
pub const MUTED: COLORREF = rgb(0x9A, 0x9A, 0xA4);
pub const OK: COLORREF = rgb(0x22, 0xC5, 0x5E);
pub const DANGER_BG: COLORREF = rgb(0x3A, 0x19, 0x16);

pub fn make_font(height: i32, weight: i32) -> HFONT {
    // SAFETY: creates a Segoe UI font for GDI ClearType text rendering.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

pub fn fill_rect(hdc: HDC, r: RECT, color: COLORREF) {
    // SAFETY: creates and deletes a solid brush immediately after FillRect.
    unsafe {
        let brush = CreateSolidBrush(color);
        let _ = FillRect(hdc, &r, brush);
        let _ = DeleteObject(brush.into());
    }
}

pub fn round_box(hdc: HDC, r: RECT, radius: i32, fill: COLORREF, border: COLORREF) {
    // SAFETY: saves and restores GDI objects cleanly.
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_b = SelectObject(hdc, brush.into());
        let old_p = SelectObject(hdc, pen.into());
        let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(pen.into());
    }
}

pub fn draw_text(hdc: HDC, text: &str, mut r: RECT, font: HFONT, color: COLORREF, center: bool) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: selects font, sets transparent bg, draws clipped text, restores font.
    unsafe {
        let old_f = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        let mut flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
        flags |= if center { DT_CENTER } else { DT_LEFT };
        DrawTextW(hdc, &mut wide, &mut r, flags);
        SelectObject(hdc, old_f);
    }
}

pub fn draw_text_wrap(hdc: HDC, text: &str, mut r: RECT, font: HFONT, color: COLORREF) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: wraps multiline text inside `r`.
    unsafe {
        let old_f = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        let flags = windows::Win32::Graphics::Gdi::DT_LEFT
            | windows::Win32::Graphics::Gdi::DT_WORDBREAK
            | DT_END_ELLIPSIS;
        DrawTextW(hdc, &mut wide, &mut r, flags);
        let _ = DT_CALCRECT;
        SelectObject(hdc, old_f);
    }
}

pub fn draw_toggle(hdc: HDC, r: RECT, on: bool) {
    let h = r.bottom - r.top;
    let fill = if on { ACCENT } else { ELEVATED };
    let border = if on { ACCENT } else { BORDER };
    round_box(hdc, r, h, fill, border);
    let pad = 3;
    let knob = h - pad * 2;
    let kx = if on { r.right - pad - knob } else { r.left + pad };
    // SAFETY: draws circular toggle thumb.
    unsafe {
        let brush = CreateSolidBrush(TEXT);
        let pen = CreatePen(PS_SOLID, 1, if on { ACCENT_HOVER } else { TEXT });
        let old_b = SelectObject(hdc, brush.into());
        let old_p = SelectObject(hdc, pen.into());
        let _ = Ellipse(hdc, kx, r.top + pad, kx + knob, r.top + pad + knob);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(pen.into());
    }
}

pub fn draw_dot(hdc: HDC, cx: i32, cy: i32, rad: i32, color: COLORREF) {
    // SAFETY: draws solid status indicator dot.
    unsafe {
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 1, color);
        let old_b = SelectObject(hdc, brush.into());
        let old_p = SelectObject(hdc, pen.into());
        let _ = Ellipse(hdc, cx - rad, cy - rad, cx + rad, cy + rad);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(pen.into());
    }
}

pub fn pt_in(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}
