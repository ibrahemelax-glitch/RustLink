// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared Windows helpers for Rust Link (COM, registry, dark title bar, shell dialogs).

#![allow(unsafe_code)]

pub mod audio_out;
pub mod autostart;
pub mod clipboard;
pub mod h264;
pub mod icon;
pub mod image;
pub mod send_menu;
pub mod single_instance;
pub mod toast;

use std::path::{Path, PathBuf};

use windows::{
    Win32::{
        Foundation::{ERROR_SUCCESS, HWND},
        Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            Registry::{HKEY, RRF_RT_REG_SZ, RegGetValueW},
        },
        UI::{
            Controls::Dialogs::{
                GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
                OFN_PATHMUSTEXIST, OPENFILENAMEW,
            },
            Shell::ShellExecuteW,
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

/// Runs `f` with apartment-threaded COM initialized on the current thread.
pub fn with_com<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: balanced below; RPC_E_CHANGED_MODE leaves existing COM usable.
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let result = f();
    if initialized {
        // SAFETY: pairs with successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
    result
}

/// Reads a `REG_SZ` string value from `hive\subkey\value`.
#[allow(dead_code)]
pub fn reg_string(hive: HKEY, subkey: &str, value: &str) -> Option<String> {
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    let mut size = 0u32;
    // SAFETY: size query only.
    let status =
        unsafe { RegGetValueW(hive, &subkey, &value, RRF_RT_REG_SZ, None, None, Some(&mut size)) };
    if status != ERROR_SUCCESS || !(2..=65_536).contains(&size) {
        return None;
    }
    let mut buf = vec![0u16; (size as usize / 2) + 1];
    let mut byte_len = (buf.len() * 2) as u32;
    // SAFETY: buf holds byte_len bytes.
    let status = unsafe {
        RegGetValueW(
            hive,
            &subkey,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// Turns a local file path into a `file:///` URL safe for Windows toast XML.
pub fn file_url(path: &Path) -> String {
    url::Url::from_file_path(path)
        .map(|u| u.to_string())
        .unwrap_or_else(|()| format!("file:///{}", path.to_string_lossy().replace('\\', "/")))
}

/// Enables the dark window title bar on Windows 10 (20H1+/22H2 build 19041+).
pub fn apply_dark_title_bar(hwnd: HWND) {
    let dark: i32 = 1;
    // SAFETY: standard DWM attribute call with valid 4-byte BOOL value.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&dark).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// Opens a URL (`http`/`https`) with the default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("unsupported URL scheme".into());
    }
    let target = HSTRING::from(parsed.as_str());
    // SAFETY: ShellExecuteW launches the registered default handler.
    let res = unsafe {
        ShellExecuteW(None, w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
    };
    if res.0 as isize <= 32 {
        return Err(format!("ShellExecuteW failed ({})", res.0 as isize));
    }
    Ok(())
}

/// Opens a local folder in File Explorer.
pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let target = HSTRING::from(path.as_os_str());
    // SAFETY: opens folder path in Explorer.
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("explore"),
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Shows the native Win32 multi-file picker dialog and returns selected paths.
pub fn pick_files(owner: HWND, title: &str) -> Vec<PathBuf> {
    let mut buf = vec![0u16; 32_768];
    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let filter: Vec<u16> = "All Files\0*.*\0\0".encode_utf16().collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title_w.as_ptr()),
        Flags: OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    // SAFETY: ofn pointers remain live for the duration of GetOpenFileNameW.
    let ok = unsafe { GetOpenFileNameW(&mut ofn) }.as_bool();
    if !ok {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < buf.len() {
        let Some(rel_end) = buf[start..].iter().position(|&c| c == 0) else { break };
        if rel_end == 0 {
            break;
        }
        parts.push(String::from_utf16_lossy(&buf[start..start + rel_end]));
        start += rel_end + 1;
    }
    match parts.as_slice() {
        [] => Vec::new(),
        [single] => vec![PathBuf::from(single)],
        [dir, rest @ ..] => {
            let base = PathBuf::from(dir);
            rest.iter().map(|name| base.join(name)).collect()
        }
    }
}

/// Converts a Rust string to a null-terminated UTF-16 vector.
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
