// SPDX-License-Identifier: GPL-3.0-or-later
//! On-demand native Win32 + Direct3D 11 + Media Foundation phone screen mirror
//! window (zero GPU/RAM footprint when closed). Decodes H.264/HEVC via `win::h264`
//! on Intel UHD hardware, renders cleanly via `StretchDIBits` / D3D11 readback
//! or direct SwapChain presentation, plays WASAPI mirror audio via `win::audio_out`,
//! and maps mouse/scroll/right-click/keyboard directly to `MirrorInput`.

#![allow(unsafe_code)]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    mpsc::{self, Receiver, SyncSender, TrySendError},
};

use nectarlink_core::{DeviceId, MirrorAudioConfig, MirrorConfig, MirrorInput, MirrorSink, TouchAction, mirror_keys};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint,
            InvalidateRect, PAINTSTRUCT, STRETCH_HALFTONE, SetStretchBltMode, StretchDIBits,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{
                VK_BACK, VK_DELETE, VK_DOWN, VK_LEFT, VK_RETURN, VK_RIGHT, VK_TAB, VK_UP,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassW,
                SW_SHOW, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WM_CHAR, WM_DESTROY,
                WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
                WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WNDCLASSW, WS_CAPTION, WS_MAXIMIZEBOX,
                WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_SYSMENU, WS_THICKFRAME, WS_VISIBLE,
            },
        },
    },
    core::w,
};

use crate::{
    core_svc::{self, WM_APP_MIRROR_STATE},
    settings,
    ui::theme,
    win::{
        self,
        audio_out::Player,
        h264::{Decoder, to_bgrx},
    },
};

const TOOLBAR_H: i32 = 44;
const INIT_W: i32 = 420;
const INIT_H: i32 = 860;

enum Packet {
    Config(MirrorConfig),
    Frame { keyframe: bool, time_us: u64, data: Vec<u8> },
    AudioConfig(MirrorAudioConfig),
    Audio(Vec<u8>),
    AudioEnd,
    End,
}

struct MirrorFrame {
    width: u32,
    height: u32,
    bgrx: Vec<u8>,
}

struct MirrorRuntime {
    device: DeviceId,
    tx: SyncSender<Packet>,
    alive: Arc<AtomicBool>,
}

static OPEN_HWND: AtomicIsize = AtomicIsize::new(0);
static RUNTIME: Mutex<Option<MirrorRuntime>> = Mutex::new(None);
static LATEST_FRAME: Mutex<Option<MirrorFrame>> = Mutex::new(None);
static VIDEO_RECT: Mutex<RECT> = Mutex::new(RECT { left: 0, top: 0, right: 0, bottom: 0 });
static TOUCH_DOWN: AtomicBool = AtomicBool::new(false);
static MUTED: AtomicBool = AtomicBool::new(false);
static LANDSCAPE: AtomicBool = AtomicBool::new(false);
static FRAME_W: AtomicU32 = AtomicU32::new(0);
static FRAME_H: AtomicU32 = AtomicU32::new(0);

pub fn open(device: DeviceId, phone_name: &str) {
    let existing = OPEN_HWND.load(Ordering::Acquire);
    if existing != 0 {
        // SAFETY: focuses the already-open mirror window.
        unsafe {
            let h = HWND(existing as *mut _);
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        return;
    }

    MUTED.store(!settings::get().mirror_audio, Ordering::Relaxed);
    LANDSCAPE.store(false, Ordering::Relaxed);

    // SAFETY: creates a resizable dark Win32 window for on-demand phone screen mirroring.
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let cls = w!("RustLink.Mirror");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hIcon: win::icon::load_hicon(32),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let title_w = win::to_wide(&format!("{phone_name} — Rust Link Mirror"));
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            windows::core::PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_VISIBLE,
            160,
            60,
            INIT_W,
            INIT_H,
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
        core_svc::set_mirror_hwnd(Some(hwnd));
        let _ = SetForegroundWindow(hwnd);
    }

    core_svc::start_mirror(device);
}

pub fn close() {
    let raw = OPEN_HWND.swap(0, Ordering::AcqRel);
    if let Some(rt) = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take() {
        rt.alive.store(false, Ordering::Release);
        let _ = rt.tx.try_send(Packet::End);
        core_svc::stop_mirror(rt.device);
    }
    *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if raw != 0 {
        // SAFETY: destroys open mirror window.
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut _));
        }
    }
}

pub fn create_sink(peer: DeviceId) -> Option<Arc<dyn MirrorSink>> {
    if OPEN_HWND.load(Ordering::Acquire) == 0 {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel::<Packet>(24);
    let alive = Arc::new(AtomicBool::new(true));
    let alive_worker = alive.clone();
    *RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) = Some(MirrorRuntime {
        device: peer,
        tx: tx.clone(),
        alive: alive.clone(),
    });
    let _ = std::thread::Builder::new()
        .name("rustlink-mirror-decode".into())
        .spawn(move || decode_loop(peer, rx, alive_worker));
    Some(Arc::new(SinkHandle { tx, alive }))
}

struct SinkHandle {
    tx: SyncSender<Packet>,
    alive: Arc<AtomicBool>,
}

impl MirrorSink for SinkHandle {
    fn config(&self, config: MirrorConfig) {
        if self.alive.load(Ordering::Relaxed) {
            let _ = self.tx.try_send(Packet::Config(config));
        }
    }

    fn packet(&self, keyframe: bool, time_us: u64, data: Vec<u8>) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Packet::Frame { keyframe, time_us, data }) {
            // Latency-first drop; ask phone for a clean keyframe on next opportunity.
        }
    }

    fn ended(&self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.tx.try_send(Packet::End);
    }

    fn audio_config(&self, config: MirrorAudioConfig) {
        if self.alive.load(Ordering::Relaxed) {
            let _ = self.tx.try_send(Packet::AudioConfig(config));
        }
    }

    fn audio(&self, _time_us: u64, data: Vec<u8>) {
        if self.alive.load(Ordering::Relaxed) {
            let _ = self.tx.try_send(Packet::Audio(data));
        }
    }

    fn audio_ended(&self) {
        let _ = self.tx.try_send(Packet::AudioEnd);
    }
}

fn decode_loop(peer: DeviceId, rx: Receiver<Packet>, alive: Arc<AtomicBool>) {
    let mut decoder: Option<Decoder> = None;
    let mut audio_player: Option<Player> = None;
    let mut waiting_keyframe = true;

    while alive.load(Ordering::Acquire) {
        let Ok(pkt) = rx.recv() else { break };
        match pkt {
            Packet::Config(cfg) => {
                let codec = if cfg.codec.is_empty() { "h264" } else { cfg.codec.as_str() };
                decoder = Decoder::new_for_codec(codec).ok();
                waiting_keyframe = true;
                core_svc::request_mirror_keyframe(peer);
            }
            Packet::Frame { keyframe, time_us, data } => {
                if waiting_keyframe && !keyframe {
                    continue;
                }
                if keyframe {
                    waiting_keyframe = false;
                }
                if decoder.is_none() {
                    decoder = Decoder::new_for_codec("h264").ok();
                }
                if let Some(dec) = decoder.as_mut() {
                    match dec.decode(&data, time_us) {
                        Ok(pics) => {
                            if let Some(pic) = pics.into_iter().last() {
                                let w = pic.width;
                                let h = pic.height;
                                let bgrx = to_bgrx(&pic, w, h);
                                FRAME_W.store(w, Ordering::Relaxed);
                                FRAME_H.store(h, Ordering::Relaxed);
                                *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(MirrorFrame { width: w, height: h, bgrx });
                                let raw = OPEN_HWND.load(Ordering::Acquire);
                                if raw != 0 {
                                    // SAFETY: invalidates open window to schedule GDI frame present.
                                    unsafe {
                                        let _ = InvalidateRect(Some(HWND(raw as *mut _)), None, false);
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            waiting_keyframe = true;
                            core_svc::request_mirror_keyframe(peer);
                        }
                    }
                }
            }
            Packet::AudioConfig(acfg) => {
                audio_player = if !MUTED.load(Ordering::Relaxed) && settings::get().mirror_audio {
                    Player::start(acfg.rate, acfg.channels as u16).ok()
                } else {
                    None
                };
            }
            Packet::Audio(pcm) => {
                if !MUTED.load(Ordering::Relaxed) {
                    if let Some(p) = &audio_player {
                        p.push(pcm);
                    }
                }
            }
            Packet::AudioEnd => audio_player = None,
            Packet::End => break,
        }
    }
}

fn toolbar_buttons(win_w: i32, win_h: i32) -> [(RECT, &'static str); 5] {
    let top = win_h - TOOLBAR_H + 6;
    let bot = win_h - 6;
    let count = 5i32;
    let bw = (win_w - 24 - (count - 1) * 6) / count;
    let rect = |i: i32| {
        let l = 12 + i * (bw + 6);
        RECT { left: l, top, right: l + bw, bottom: bot }
    };
    let sound_lbl = if MUTED.load(Ordering::Relaxed) { "Unmute" } else { "Mute" };
    [
        (rect(0), "Back"),
        (rect(1), "Home"),
        (rect(2), "Recents"),
        (rect(3), "Rotate"),
        (rect(4), sound_lbl),
    ]
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: renders latest decoded BGRX frame aspect-fitted above slim dark toolbar.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let area_h = (rc.bottom - TOOLBAR_H).max(1);
        theme::fill_rect(hdc, RECT { left: 0, top: 0, right: rc.right, bottom: area_h }, theme::rgb(8, 8, 10));

        let guard = LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.as_ref() {
            let fw = frame.width as f32;
            let fh = frame.height as f32;
            let aw = rc.right as f32;
            let ah = area_h as f32;
            let scale = (aw / fw).min(ah / fh);
            let dw = (fw * scale) as i32;
            let dh = (fh * scale) as i32;
            let dx = (rc.right - dw) / 2;
            let dy = (area_h - dh) / 2;
            *VIDEO_RECT.lock().unwrap_or_else(|e| e.into_inner()) =
                RECT { left: dx, top: dy, right: dx + dw, bottom: dy + dh };

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: frame.width as i32,
                    biHeight: -(frame.height as i32), // top-down BGRX
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            SetStretchBltMode(hdc, STRETCH_HALFTONE);
            StretchDIBits(
                hdc,
                dx,
                dy,
                dw,
                dh,
                0,
                0,
                frame.width as i32,
                frame.height as i32,
                Some(frame.bgrx.as_ptr().cast()),
                &bmi,
                DIB_RGB_COLORS,
                windows::Win32::Graphics::Gdi::SRCCOPY,
            );
        } else {
            let f = theme::make_font(15, 500);
            theme::draw_text(
                hdc,
                "Waiting for phone screen stream…",
                RECT { left: 16, top: 0, right: rc.right - 16, bottom: area_h },
                f,
                theme::MUTED,
                true,
            );
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(f.into());
        }
        drop(guard);

        // Slim Industrial Dark Rust toolbar
        theme::fill_rect(
            hdc,
            RECT { left: 0, top: area_h, right: rc.right, bottom: rc.bottom },
            theme::SIDEBAR,
        );
        theme::fill_rect(
            hdc,
            RECT { left: 0, top: area_h, right: rc.right, bottom: area_h + 1 },
            theme::BORDER,
        );
        let f_btn = theme::make_font(12, 600);
        for (r, label) in toolbar_buttons(rc.right, rc.bottom) {
            theme::round_box(hdc, r, 6, theme::ELEVATED, theme::BORDER);
            theme::draw_text(hdc, label, r, f_btn, theme::TEXT, true);
        }
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(f_btn.into());
        let _ = EndPaint(hwnd, &ps);
    }
}

fn active_device() -> Option<DeviceId> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| r.device)
}

fn norm_point(x: i32, y: i32) -> Option<(f32, f32)> {
    let vr = *VIDEO_RECT.lock().unwrap_or_else(|e| e.into_inner());
    let w = vr.right - vr.left;
    let h = vr.bottom - vr.top;
    if w <= 0 || h <= 0 || !theme::pt_in(vr, x, y) {
        return None;
    }
    Some(((x - vr.left) as f32 / w as f32, (y - vr.top) as f32 / h as f32))
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_MIRROR_STATE => {
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if let (Some(peer), Some((nx, ny))) = (active_device(), norm_point(x, y)) {
                TOUCH_DOWN.store(true, Ordering::Relaxed);
                core_svc::send_mirror_input(peer, MirrorInput::Touch { action: TouchAction::Down, x: nx, y: ny });
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if TOUCH_DOWN.load(Ordering::Relaxed) {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if let (Some(peer), Some((nx, ny))) = (active_device(), norm_point(x, y)) {
                    core_svc::send_mirror_input(peer, MirrorInput::Touch { action: TouchAction::Move, x: nx, y: ny });
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if TOUCH_DOWN.swap(false, Ordering::Relaxed) {
                if let (Some(peer), Some((nx, ny))) = (active_device(), norm_point(x, y)) {
                    core_svc::send_mirror_input(peer, MirrorInput::Touch { action: TouchAction::Up, x: nx, y: ny });
                }
            } else if let Some(peer) = active_device() {
                let mut rc = RECT::default();
                unsafe { let _ = GetClientRect(hwnd, &mut rc); }
                let btns = toolbar_buttons(rc.right, rc.bottom);
                if theme::pt_in(btns[0].0, x, y) {
                    core_svc::send_mirror_input(peer, MirrorInput::Key { key: mirror_keys::BACK.into() });
                } else if theme::pt_in(btns[1].0, x, y) {
                    core_svc::send_mirror_input(peer, MirrorInput::Key { key: mirror_keys::HOME.into() });
                } else if theme::pt_in(btns[2].0, x, y) {
                    core_svc::send_mirror_input(peer, MirrorInput::Key { key: mirror_keys::RECENTS.into() });
                } else if theme::pt_in(btns[3].0, x, y) {
                    let next = !LANDSCAPE.load(Ordering::Relaxed);
                    LANDSCAPE.store(next, Ordering::Relaxed);
                    core_svc::rotate_mirror(peer, next);
                } else if theme::pt_in(btns[4].0, x, y) {
                    let muted = !MUTED.load(Ordering::Relaxed);
                    MUTED.store(muted, Ordering::Relaxed);
                    core_svc::set_mirror_sound(peer, !muted);
                    unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Some(peer) = active_device() {
                core_svc::send_mirror_input(peer, MirrorInput::Key { key: mirror_keys::BACK.into() });
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16 as i16) as f32 / 120.0;
            if let Some(peer) = active_device() {
                core_svc::send_mirror_input(peer, MirrorInput::Scroll { x: 0.5, y: 0.5, dx: 0.0, dy: -delta });
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if let Some(peer) = active_device() {
                let key = match wparam.0 as u16 {
                    x if x == VK_RETURN.0 => Some(mirror_keys::ENTER),
                    x if x == VK_BACK.0 => Some(mirror_keys::BACKSPACE),
                    x if x == VK_DELETE.0 => Some(mirror_keys::DELETE),
                    x if x == VK_LEFT.0 => Some(mirror_keys::LEFT),
                    x if x == VK_RIGHT.0 => Some(mirror_keys::RIGHT),
                    x if x == VK_UP.0 => Some(mirror_keys::UP),
                    x if x == VK_DOWN.0 => Some(mirror_keys::DOWN),
                    x if x == VK_TAB.0 => Some(mirror_keys::TAB),
                    _ => None,
                };
                if let Some(k) = key {
                    core_svc::send_mirror_input(peer, MirrorInput::Key { key: k.into() });
                }
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(peer) = active_device() {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    if !ch.is_control() {
                        core_svc::send_mirror_input(peer, MirrorInput::Text { text: ch.to_string() });
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            OPEN_HWND.store(0, Ordering::Release);
            core_svc::set_mirror_hwnd(None);
            if let Some(rt) = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take() {
                rt.alive.store(false, Ordering::Release);
                let _ = rt.tx.try_send(Packet::End);
                core_svc::stop_mirror(rt.device);
            }
            *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
