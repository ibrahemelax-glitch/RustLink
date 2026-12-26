# Rust Link

Ultra-light **pure-Rust** Windows 10/11 companion built for paired Android phones running **LinkLite / NectarLink** — **zero Qt, zero QML, zero C++, zero webview**.

## Identity
- **Aesthetic:** Industrial Dark Rust (`#111113` charcoal, `#CE422B` copper accent, custom forged interlocking link icon)
- **Language:** English
- **Runtime:** Pure Rust + Win32 + Direct3D 11 + Media Foundation + WASAPI + `nectarlink-core` (`iroh` + `tokio`)
- **Data directory:** `%APPDATA%\RustLink` (independent from LinkLite)
- **Compatibility:** Speaks the standard `nectarlink-protocol` wire format so existing `LinkLite` Android APKs pair and connect directly.

## Included Features
- **Notifications & OTP Auto-Copy** (Windows Toasts with inline replies & actions)
- **Clipboard Sync** (two-way text, images, encrypted history & optional password sync)
- **File & Folder Transfers** + File Explorer **`Send with Rust Link`** right-click menu (`rustlink_shellmenu.dll` + top-level Windows 10 context menu)
- **Open/Send Links (Handoff)**
- **On-Demand Phone Screen Mirroring** (native Win32 window, Intel UHD hardware H.264/HEVC decode, touch/scroll/right-click Back/keyboard input, WASAPI mirror audio)
- **LocalSend** LAN file send/receive with Accept/Decline toast prompts

## UI Surfaces (On-Demand, 0 Idle Window RAM)
- **System Tray** icon + quick toggle menu
- **Settings** (dark custom-painted Win32 window: Devices, Sync, Transfers, Mirror, System)
- **Pair Phone (QR)** (dark Win32 window with 6-digit SAS verification)
- **Mirror** (dark resizable Win32 window with slim bottom control bar)

## Building
GitHub Actions CI (`.github/workflows/ci.yml`) runs Clippy, unit tests, Release build, NSIS packaging, and silent install/uninstall smoke tests automatically on `windows-latest`, producing `RustLink-0.1.0-x64-setup.exe`.

## License
- `desktop/rustlink`, `desktop/shellmenu`, `desktop/installer`, `assets`: `GPL-3.0-or-later`
- `core/nectarlink-*`: `MPL-2.0` (derived from `LinkLite` / `NectarLink`)
