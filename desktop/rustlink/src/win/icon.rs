// SPDX-License-Identifier: GPL-3.0-or-later
//! Embedded app icon access (HICON for tray/windows + PNG for Windows toasts).

#![allow(unsafe_code)]

use std::path::Path;

use windows::{
    Win32::{
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, LoadImageW,
        },
    },
    core::PCWSTR,
};

const ICON_PNG_256: &[u8] = include_bytes!("../../../../assets/rustlink-256.png");

/// Resource ID declared in `desktop/rustlink/rustlink.rc`.
pub const APP_ICON_RES_ID: usize = 1;

/// Loads the shared embedded app icon at the requested square size (0 = default).
pub fn load_hicon(size: i32) -> HICON {
    // SAFETY: loads icon resource ID 1 embedded in our own executable.
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let flags = if size == 0 { LR_DEFAULTSIZE | LR_SHARED } else { LR_SHARED };
        LoadImageW(
            Some(hinst.into()),
            PCWSTR(APP_ICON_RES_ID as *const u16),
            IMAGE_ICON,
            size,
            size,
            flags,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    }
}

/// Writes the bundled 256×256 Rust Link PNG icon to `path` for Windows toast branding.
pub fn write_png(path: &Path, _size: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, ICON_PNG_256)
}
