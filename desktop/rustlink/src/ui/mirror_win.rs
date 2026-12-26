// SPDX-License-Identifier: GPL-3.0-or-later
//! On-demand native Win32 + Direct3D 11 + IDXGISwapChain1 phone screen mirror
//! window (zero GPU/RAM footprint when closed).
//!
//! Architecture (aligned with `scrcpy` and `LinkLite` low-latency design):
//! - Audio NEVER shares the video queue: `audio()` feeds WASAPI `Player::push`
//!   directly on its own lock-free-bounded ring thread.
//! - Video uses a dedicated small queue (`VIDEO_BACKLOG = 12`); `Config` uses
//!   blocking `send()` so format headers are never dropped; `Full` drops ask
//!   the phone for a fresh keyframe (throttled to 500 ms).
//! - Decodes via `Decoder::new_gpu(codec)` (Intel UHD hardware H.264/HEVC/AV1)
//!   and blits NV12 surfaces straight into a `FLIP_DISCARD` `IDXGISwapChain1`
//!   with `SetMaximumFrameLatency(1)` (zero CPU readback), falling back to GDI
//!   `StretchDIBits` automatically if hardware rendering is unavailable.

#![allow(unsafe_code)]

use std::{
    mem::ManuallyDrop,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    time::{Duration, Instant},
};

use nectarlink_core::{
    DeviceId, MirrorAudioConfig, MirrorConfig, MirrorInput, MirrorSink, TouchAction, mirror_keys,
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Direct3D11::{
                D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_VIDEO_COLOR,
                D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
                D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11Texture2D, ID3D11VideoContext,
                ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
                ID3D11VideoProcessorEnumerator,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
                },
                DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice, IDXGIDevice1,
                IDXGIFactory2, IDXGISwapChain1,
            },
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint,
                InvalidateRect, PAINTSTRUCT, SRCCOPY, STRETCH_HALFTONE, SetStretchBltMode,
                StretchDIBits,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{
                SetFocus, VK_BACK, VK_DELETE, VK_DOWN, VK_LEFT, VK_RETURN, VK_RIGHT, VK_TAB, VK_UP,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, MoveWindow,
                RegisterClassW, SW_HIDE, SW_SHOW, SetForegroundWindow, SetWindowTextW, ShowWindow,
                WINDOW_EX_STYLE, WM_CHAR, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SIZE,
                WNDCLASSW, WS_CAPTION, WS_CHILD, WS_CLIPSIBLINGS, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
                WS_OVERLAPPEDWINDOW, WS_SYSMENU, WS_THICKFRAME, WS_VISIBLE,
            },
        },
    },
    core::{Interface, PCWSTR, w},
};

use crate::{
    core_svc::{self, WM_APP_MIRROR_STATE},
    settings,
    ui::theme,
    win::{
        self,
        audio_out::Player,
        h264::{Colors, Decoder, to_bgrx},
    },
};

const TOOLBAR_H: i32 = 44;
const INIT_W: i32 = 420;
const INIT_H: i32 = 860;
const VIDEO_BACKLOG: usize = 12;
const KEYFRAME_THROTTLE: Duration = Duration::from_millis(500);
const STATS_EVERY: Duration = Duration::from_secs(5);

enum VideoMsg {
    Config(MirrorConfig),
    Frame { keyframe: bool, time_us: u64, data: Vec<u8> },
    End,
}

struct MirrorFrame {
    width: u32,
    height: u32,
    bgrx: Vec<u8>,
}

struct MirrorRuntime {
    device: DeviceId,
    video_tx: SyncSender<VideoMsg>,
    sink: Arc<SinkHandle>,
    alive: Arc<AtomicBool>,
}

static OPEN_HWND: AtomicIsize = AtomicIsize::new(0);
static VIDEO_HWND: AtomicIsize = AtomicIsize::new(0);
static RUNTIME: Mutex<Option<MirrorRuntime>> = Mutex::new(None);
static LATEST_FRAME: Mutex<Option<MirrorFrame>> = Mutex::new(None);
static STATUS_TEXT: Mutex<Option<String>> = Mutex::new(None);
static PHONE_NAME: Mutex<Option<String>> = Mutex::new(None);
static VIDEO_RECT: Mutex<RECT> = Mutex::new(RECT { left: 0, top: 0, right: 0, bottom: 0 });
static TOUCH_DOWN: AtomicBool = AtomicBool::new(false);
static MUTED: AtomicBool = AtomicBool::new(false);
static LANDSCAPE: AtomicBool = AtomicBool::new(false);
static GPU_ACTIVE: AtomicBool = AtomicBool::new(false);
static VIEW_W: AtomicU32 = AtomicU32::new(INIT_W as u32);
static VIEW_H: AtomicU32 = AtomicU32::new((INIT_H - TOOLBAR_H) as u32);
static DROPPED_FRAMES: AtomicU64 = AtomicU64::new(0);

struct SinkHandle {
    peer: DeviceId,
    video_tx: SyncSender<VideoMsg>,
    audio: Mutex<Option<Player>>,
    alive: Arc<AtomicBool>,
    last_kf_req: Mutex<Instant>,
}

impl SinkHandle {
    fn request_keyframe(&self) {
        let mut last = self.last_kf_req.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() >= KEYFRAME_THROTTLE {
            *last = Instant::now();
            drop(last);
            core_svc::request_mirror_keyframe(self.peer);
        }
    }
}

impl MirrorSink for SinkHandle {
    fn config(&self, config: MirrorConfig) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        tracing::info!(
            codec = %config.codec,
            width = config.width,
            height = config.height,
            "mirror video config received"
        );
        // Never drop format config: decoder cannot run without it.
        let _ = self.video_tx.send(VideoMsg::Config(config));
    }

    fn packet(&self, keyframe: bool, time_us: u64, data: Vec<u8>) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        match self.video_tx.try_send(VideoMsg::Frame { keyframe, time_us, data }) {
            Ok(()) => {}
            Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                DROPPED_FRAMES.fetch_add(1, Ordering::Relaxed);
                self.request_keyframe();
            }
        }
    }

    fn ended(&self) {
        tracing::info!("mirror video stream ended");
        self.alive.store(false, Ordering::Release);
        *self.audio.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.video_tx.try_send(VideoMsg::End);
    }

    fn audio_config(&self, config: MirrorAudioConfig) {
        tracing::info!(rate = config.rate, channels = config.channels, "mirror audio config");
        let player = if settings::get().mirror_audio {
            Player::start(config.rate, u16::from(config.channels))
                .inspect_err(|e| tracing::warn!(error = %e, "mirror audio failed"))
                .ok()
        } else {
            None
        };
        *self.audio.lock().unwrap_or_else(|e| e.into_inner()) = player;
    }

    fn audio(&self, _time_us: u64, data: Vec<u8>) {
        // Audio bypasses the video queue completely so PCM bursts can never drop keyframes.
        if !self.alive.load(Ordering::Relaxed) || MUTED.load(Ordering::Relaxed) {
            return;
        }
        if let Some(p) = self.audio.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            p.push(data);
        }
    }

    fn audio_ended(&self) {
        *self.audio.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

struct SwapChainPresenter {
    hwnd: HWND,
    device: ID3D11Device,
    device_raw: usize,
    swap_chain: IDXGISwapChain1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_size: (u32, u32),
    output_size: (u32, u32),
}

impl SwapChainPresenter {
    fn new(
        hwnd: HWND,
        device: &ID3D11Device,
        input_size: (u32, u32),
        output_size: (u32, u32),
    ) -> windows::core::Result<Self> {
        let output_size = (output_size.0.max(2), output_size.1.max(2));
        // SAFETY: builds a low-latency flip-discard swapchain on the decoder's D3D11 device.
        let swap_chain = unsafe {
            let dxgi_dev: IDXGIDevice = device.cast()?;
            if let Ok(dxgi_dev1) = device.cast::<IDXGIDevice1>() {
                let _ = dxgi_dev1.SetMaximumFrameLatency(1);
            }
            let adapter: IDXGIAdapter = dxgi_dev.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: output_size.0,
                Height: output_size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None)?
        };
        let (enumerator, processor) = create_video_processor(device, input_size, output_size)?;
        Ok(Self {
            hwnd,
            device: device.clone(),
            device_raw: device.as_raw() as usize,
            swap_chain,
            enumerator,
            processor,
            input_size,
            output_size,
        })
    }

    fn present(
        &mut self,
        source: &ID3D11Texture2D,
        index: u32,
        visible: (u32, u32),
        target: (u32, u32),
        colors: Colors,
    ) -> windows::core::Result<RECT> {
        let target = (target.0.max(2), target.1.max(2));
        // SAFETY: queries texture desc on the owning D3D11 device.
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut src_desc) };

        if target != self.output_size {
            // SAFETY: resizes swapchain buffers when child HWND size changes.
            unsafe {
                self.swap_chain.ResizeBuffers(
                    0,
                    target.0,
                    target.1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
            }
            self.output_size = target;
            let (enumerator, processor) =
                create_video_processor(&self.device, (src_desc.Width, src_desc.Height), target)?;
            self.enumerator = enumerator;
            self.processor = processor;
            self.input_size = (src_desc.Width, src_desc.Height);
        } else if (src_desc.Width, src_desc.Height) != self.input_size {
            let (enumerator, processor) =
                create_video_processor(&self.device, (src_desc.Width, src_desc.Height), target)?;
            self.enumerator = enumerator;
            self.processor = processor;
            self.input_size = (src_desc.Width, src_desc.Height);
        }

        let fw = visible.0.max(1) as f32;
        let fh = visible.1.max(1) as f32;
        let aw = target.0 as f32;
        let ah = target.1 as f32;
        let scale = (aw / fw).min(ah / fh);
        let dw = (fw * scale).round().max(1.0) as i32;
        let dh = (fh * scale).round().max(1.0) as i32;
        let dx = ((target.0 as i32) - dw) / 2;
        let dy = ((target.1 as i32) - dh) / 2;
        let dst_rect = RECT { left: dx, top: dy, right: dx + dw, bottom: dy + dh };
        let src_rect = RECT { left: 0, top: 0, right: visible.0 as i32, bottom: visible.1 as i32 };
        let out_rect = RECT { left: 0, top: 0, right: target.0 as i32, bottom: target.1 as i32 };

        // SAFETY: blits decoded NV12 GPU surface straight into swapchain backbuffer.
        unsafe {
            let backbuffer: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let video: ID3D11VideoDevice = self.device.cast()?;
            let mut output_view = None;
            video.CreateVideoProcessorOutputView(
                &backbuffer,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                },
                Some(&mut output_view),
            )?;
            let output_view = output_view.ok_or(E_FAIL)?;

            let mip_levels = src_desc.MipLevels.max(1);
            let mut input_view = None;
            video.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: index % mip_levels,
                            ArraySlice: index / mip_levels,
                        },
                    },
                },
                Some(&mut input_view),
            )?;

            let immediate = self.device.GetImmediateContext()?;
            let video_ctx: ID3D11VideoContext = immediate.cast()?;
            video_ctx.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src_rect));
            video_ctx.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst_rect));
            video_ctx.VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&out_rect));
            video_ctx.VideoProcessorSetStreamAutoProcessingMode(&self.processor, 0, false);
            video_ctx.VideoProcessorSetOutputAlphaFillMode(
                &self.processor,
                D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,
                0,
            );
            video_ctx.VideoProcessorSetOutputBackgroundColor(
                &self.processor,
                false,
                &D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.031, G: 0.031, B: 0.039, A: 1.0 },
                    },
                },
            );
            if let Ok(c1) = video_ctx.cast::<ID3D11VideoContext1>() {
                let input_cs = match (colors.bt601, colors.full_range) {
                    (false, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    (false, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                    (true, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
                    (true, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
                };
                c1.VideoProcessorSetStreamColorSpace1(&self.processor, 0, input_cs);
                c1.VideoProcessorSetOutputColorSpace1(
                    &self.processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            } else {
                let ycbcr_matrix = u32::from(!colors.bt601) << 2;
                let nominal_range = (if colors.full_range { 2u32 } else { 1u32 }) << 4;
                video_ctx.VideoProcessorSetStreamColorSpace(
                    &self.processor,
                    0,
                    &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: ycbcr_matrix | nominal_range },
                );
                video_ctx.VideoProcessorSetOutputColorSpace(
                    &self.processor,
                    &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
                );
            }

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input_view),
                ..Default::default()
            };
            let blt_res = video_ctx.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            );
            drop(ManuallyDrop::take(&mut stream.pInputSurface));
            blt_res?;
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(dst_rect)
    }
}

fn create_video_processor(
    device: &ID3D11Device,
    input: (u32, u32),
    output: (u32, u32),
) -> windows::core::Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
    // SAFETY: creates D3D11 video processor matching decoder input and swapchain output.
    unsafe {
        let video: ID3D11VideoDevice = device.cast()?;
        let enumerator = video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: input.0.max(2),
            InputHeight: input.1.max(2),
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: output.0.max(2),
            OutputHeight: output.1.max(2),
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        })?;
        let processor = video.CreateVideoProcessor(&enumerator, 0)?;
        Ok((enumerator, processor))
    }
}

fn set_status(msg: impl Into<String>) {
    *STATUS_TEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.into());
    let raw = OPEN_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = InvalidateRect(Some(HWND(raw as *mut _)), None, false);
        }
    }
}

fn set_title_stats(w: u32, h: u32, fps: f32, gpu: bool) {
    let raw = OPEN_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let name = PHONE_NAME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| "Phone".into());
    let mode = if gpu { "GPU" } else { "SW" };
    let title = win::to_wide(&format!("{name} — {w}×{h} · {fps:.0} fps · {mode}"));
    unsafe {
        let _ = SetWindowTextW(HWND(raw as *mut _), PCWSTR(title.as_ptr()));
    }
}

fn ensure_runtime(device: DeviceId) -> Arc<SinkHandle> {
    let mut guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rt) = guard.as_ref()
        && rt.device == device
        && rt.alive.load(Ordering::Acquire)
    {
        return rt.sink.clone();
    }
    if let Some(old) = guard.take() {
        old.alive.store(false, Ordering::Release);
        *old.sink.audio.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = old.video_tx.try_send(VideoMsg::End);
    }

    let (video_tx, rx) = mpsc::sync_channel::<VideoMsg>(VIDEO_BACKLOG);
    let alive = Arc::new(AtomicBool::new(true));
    let sink = Arc::new(SinkHandle {
        peer: device,
        video_tx: video_tx.clone(),
        audio: Mutex::new(None),
        alive: alive.clone(),
        last_kf_req: Mutex::new(Instant::now() - KEYFRAME_THROTTLE),
    });
    let alive_worker = alive.clone();
    let sink_worker = sink.clone();
    let _ = std::thread::Builder::new()
        .name("rustlink-mirror-decode".into())
        .spawn(move || decode_loop(rx, alive_worker, sink_worker));
    *guard = Some(MirrorRuntime { device, video_tx, sink: sink.clone(), alive });
    sink
}

pub fn create_sink(peer: DeviceId) -> Option<Arc<dyn MirrorSink>> {
    if OPEN_HWND.load(Ordering::Acquire) == 0 {
        tracing::warn!("mirror_sink requested while mirror window is closed");
        return None;
    }
    Some(ensure_runtime(peer))
}

pub fn open(device: DeviceId, phone_name: &str) {
    let existing = OPEN_HWND.load(Ordering::Acquire);
    if existing != 0 {
        unsafe {
            let h = HWND(existing as *mut _);
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        return;
    }

    MUTED.store(!settings::get().mirror_audio, Ordering::Relaxed);
    LANDSCAPE.store(false, Ordering::Relaxed);
    GPU_ACTIVE.store(false, Ordering::Relaxed);
    DROPPED_FRAMES.store(0, Ordering::Relaxed);
    *PHONE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = Some(phone_name.to_owned());
    *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *STATUS_TEXT.lock().unwrap_or_else(|e| e.into_inner()) =
        Some("Allow screen sharing on your phone…".into());

    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let parent_cls = w!("RustLink.Mirror");
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hIcon: win::icon::load_hicon(32),
            lpszClassName: parent_cls,
            ..Default::default()
        });
        let video_cls = w!("RustLink.MirrorVideo");
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(video_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: video_cls,
            ..Default::default()
        });

        let title_w = win::to_wide(&format!("{phone_name} — Rust Link Mirror"));
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            parent_cls,
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW
                | WS_CAPTION
                | WS_SYSMENU
                | WS_THICKFRAME
                | WS_MINIMIZEBOX
                | WS_MAXIMIZEBOX
                | WS_VISIBLE,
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

        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let vw = rc.right.max(2);
        let vh = (rc.bottom - TOOLBAR_H).max(2);
        VIEW_W.store(vw as u32, Ordering::Relaxed);
        VIEW_H.store(vh as u32, Ordering::Relaxed);

        let child = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            video_cls,
            w!(""),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            vw,
            vh,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        )
        .ok();

        OPEN_HWND.store(hwnd.0 as isize, Ordering::Release);
        VIDEO_HWND.store(child.map_or(0, |c| c.0 as isize), Ordering::Release);
        core_svc::set_mirror_hwnd(Some(hwnd));
        let _ = SetForegroundWindow(hwnd);
    }

    let _ = ensure_runtime(device);
    tracing::info!(peer = %device, "starting phone screen mirror session");
    core_svc::start_mirror(device);
}

pub fn close() {
    let raw = OPEN_HWND.swap(0, Ordering::AcqRel);
    VIDEO_HWND.store(0, Ordering::Release);
    GPU_ACTIVE.store(false, Ordering::Release);
    if let Some(rt) = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take() {
        rt.alive.store(false, Ordering::Release);
        *rt.sink.audio.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = rt.video_tx.try_send(VideoMsg::End);
        core_svc::stop_mirror(rt.device);
    }
    *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if raw != 0 {
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut _));
        }
    }
}

fn decode_loop(rx: Receiver<VideoMsg>, alive: Arc<AtomicBool>, sink: Arc<SinkHandle>) {
    let mut decoder: Option<Decoder> = None;
    let mut presenter: Option<SwapChainPresenter> = None;
    let mut waiting_keyframe = true;
    let mut active_codec = String::from("h264");
    let mut decoder_failed = false;

    let mut total_frames = 0u64;
    let mut win_frames = 0u64;
    let mut win_decode_ms = 0f64;
    let mut win_start = Instant::now();
    let mut last_dropped = 0u64;

    while alive.load(Ordering::Acquire) {
        let Ok(pkt) = rx.recv() else { break };
        match pkt {
            VideoMsg::Config(cfg) => {
                let codec = if cfg.codec.is_empty() { "h264" } else { cfg.codec.as_str() };
                active_codec = codec.to_owned();
                presenter = None;
                match Decoder::new_gpu(codec) {
                    Ok(dec) => {
                        let mode = if dec.on_gpu() { "GPU" } else { "SW" };
                        tracing::info!(codec, mode, w = cfg.width, h = cfg.height, "mirror decoder ready");
                        set_status(format!("Waiting for first {codec} keyframe ({mode})…"));
                        decoder = Some(dec);
                        decoder_failed = false;
                    }
                    Err(e) => {
                        tracing::error!(codec, error = %e, "failed to create mirror decoder");
                        set_status(format!("No {codec} decoder available: {e}"));
                        decoder = None;
                        decoder_failed = true;
                    }
                }
                waiting_keyframe = true;
                sink.request_keyframe();
            }
            VideoMsg::Frame { keyframe, time_us, data } => {
                if decoder_failed {
                    continue;
                }
                if waiting_keyframe && !keyframe {
                    sink.request_keyframe();
                    continue;
                }
                if keyframe {
                    waiting_keyframe = false;
                }
                if decoder.is_none() {
                    match Decoder::new_gpu(&active_codec) {
                        Ok(dec) => {
                            let mode = if dec.on_gpu() { "GPU" } else { "SW" };
                            tracing::info!(codec = %active_codec, mode, "lazy mirror decoder ready");
                            decoder = Some(dec);
                        }
                        Err(e) => {
                            set_status(format!("Decoder error ({active_codec}): {e}"));
                            decoder_failed = true;
                            continue;
                        }
                    }
                }
                let Some(dec) = decoder.as_mut() else { continue };
                let t0 = Instant::now();
                match dec.decode_frames(&data, time_us) {
                    Ok(frames) => {
                        win_decode_ms += t0.elapsed().as_secs_f64() * 1000.0;
                        if let Some(frame) = frames.into_iter().last() {
                            let mut presented_gpu = false;
                            let vhwnd_raw = VIDEO_HWND.load(Ordering::Acquire);
                            if vhwnd_raw != 0
                                && let Ok(Some((tex, idx))) = frame.gpu_surface()
                            {
                                let vhwnd = HWND(vhwnd_raw as *mut _);
                                let dev_opt = unsafe { tex.GetDevice().ok() };
                                if let Some(dev) = dev_opt {
                                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                                    unsafe { tex.GetDesc(&mut desc) };
                                    let out = (VIEW_W.load(Ordering::Relaxed), VIEW_H.load(Ordering::Relaxed));
                                    let need_new = presenter.as_ref().is_none_or(|p| {
                                        p.hwnd != vhwnd || p.device_raw != dev.as_raw() as usize
                                    });
                                    if need_new {
                                        presenter = SwapChainPresenter::new(
                                            vhwnd,
                                            &dev,
                                            (desc.Width, desc.Height),
                                            out,
                                        )
                                        .inspect_err(|e| tracing::warn!(error = %e, "SwapChain init failed; falling back to GDI"))
                                        .ok();
                                    }
                                    if let Some(p) = presenter.as_mut() {
                                        match p.present(&tex, idx, (frame.width, frame.height), out, frame.colors) {
                                            Ok(rect) => {
                                                *VIDEO_RECT.lock().unwrap_or_else(|e| e.into_inner()) = rect;
                                                if !GPU_ACTIVE.swap(true, Ordering::AcqRel) {
                                                    unsafe { let _ = ShowWindow(vhwnd, SW_SHOW); }
                                                }
                                                presented_gpu = true;
                                            }
                                            Err(e) => {
                                                tracing::warn!(error = %e, "SwapChain present failed; falling back to GDI");
                                                presenter = None;
                                            }
                                        }
                                    }
                                }
                            }
                            if !presented_gpu {
                                if GPU_ACTIVE.swap(false, Ordering::AcqRel) && vhwnd_raw != 0 {
                                    unsafe { let _ = ShowWindow(HWND(vhwnd_raw as *mut _), SW_HIDE); }
                                }
                                match dec.read_frame(&frame) {
                                    Ok(pic) => {
                                        let w = pic.width;
                                        let h = pic.height;
                                        let bgrx = to_bgrx(&pic, w, h);
                                        *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(MirrorFrame { width: w, height: h, bgrx });
                                        let raw = OPEN_HWND.load(Ordering::Acquire);
                                        if raw != 0 {
                                            unsafe { let _ = InvalidateRect(Some(HWND(raw as *mut _)), None, false); }
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, "read_frame failed");
                                        set_status(format!("Frame read error: {e}"));
                                    }
                                }
                            }

                            total_frames += 1;
                            win_frames += 1;
                            if total_frames == 1 {
                                tracing::info!(
                                    codec = %active_codec,
                                    gpu = presented_gpu,
                                    w = frame.width,
                                    h = frame.height,
                                    "first mirror frame presented"
                                );
                                win_start = Instant::now();
                            } else if win_start.elapsed() >= STATS_EVERY {
                                let secs = win_start.elapsed().as_secs_f32().max(0.001);
                                let fps = win_frames as f32 / secs;
                                let avg_ms = win_decode_ms / win_frames as f64;
                                let cur_drop = DROPPED_FRAMES.load(Ordering::Relaxed);
                                let delta_drop = cur_drop - last_dropped;
                                tracing::info!(
                                    fps = format_args!("{fps:.1}"),
                                    avg_decode_ms = format_args!("{avg_ms:.2}"),
                                    dropped = delta_drop,
                                    gpu = presented_gpu,
                                    "mirror stats"
                                );
                                set_title_stats(frame.width, frame.height, fps, presented_gpu);
                                win_frames = 0;
                                win_decode_ms = 0.0;
                                win_start = Instant::now();
                                last_dropped = cur_drop;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(codec = %active_codec, error = %e, "decode_frames failed");
                        set_status(format!("Decode error ({active_codec}): {e}"));
                        waiting_keyframe = true;
                        sink.request_keyframe();
                    }
                }
            }
            VideoMsg::End => break,
        }
    }
    tracing::info!("mirror decode thread exiting");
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

fn paint_parent(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let area_h = (rc.bottom - TOOLBAR_H).max(1);

        if !GPU_ACTIVE.load(Ordering::Acquire) {
            theme::fill_rect(
                hdc,
                RECT { left: 0, top: 0, right: rc.right, bottom: area_h },
                theme::rgb(8, 8, 10),
            );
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
                        biHeight: -(frame.height as i32),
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
                    SRCCOPY,
                );
            } else {
                let msg = STATUS_TEXT
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_else(|| "Allow screen sharing on your phone…".into());
                let f = theme::make_font(15, 500);
                theme::draw_text(
                    hdc,
                    &msg,
                    RECT { left: 16, top: 0, right: rc.right - 16, bottom: area_h },
                    f,
                    theme::MUTED,
                    true,
                );
                let _ = windows::Win32::Graphics::Gdi::DeleteObject(f.into());
            }
        }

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

fn handle_pointer(msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    match msg {
        WM_LBUTTONDOWN => {
            if let (Some(peer), Some((nx, ny))) = (active_device(), norm_point(x, y)) {
                TOUCH_DOWN.store(true, Ordering::Relaxed);
                core_svc::send_mirror_input(
                    peer,
                    MirrorInput::Touch { action: TouchAction::Down, x: nx, y: ny },
                );
            }
        }
        WM_MOUSEMOVE => {
            if TOUCH_DOWN.load(Ordering::Relaxed)
                && let (Some(peer), Some((nx, ny))) = (active_device(), norm_point(x, y))
            {
                core_svc::send_mirror_input(
                    peer,
                    MirrorInput::Touch { action: TouchAction::Move, x: nx, y: ny },
                );
            }
        }
        WM_LBUTTONUP => {
            if TOUCH_DOWN.swap(false, Ordering::Relaxed)
                && let (Some(peer), Some((nx, ny))) = (active_device(), norm_point(x, y))
            {
                core_svc::send_mirror_input(
                    peer,
                    MirrorInput::Touch { action: TouchAction::Up, x: nx, y: ny },
                );
            }
        }
        WM_RBUTTONUP => {
            if let Some(peer) = active_device() {
                core_svc::send_mirror_input(peer, MirrorInput::Key { key: mirror_keys::BACK.into() });
            }
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16 as i16) as f32 / 120.0;
            if let Some(peer) = active_device() {
                core_svc::send_mirror_input(
                    peer,
                    MirrorInput::Scroll { x: 0.5, y: 0.5, dx: 0.0, dy: -delta },
                );
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn video_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let parent = OPEN_HWND.load(Ordering::Acquire);
            if parent != 0 {
                unsafe { let _ = SetFocus(Some(HWND(parent as *mut _))); }
            }
            handle_pointer(msg, wparam, lparam);
            LRESULT(0)
        }
        WM_MOUSEMOVE | WM_LBUTTONUP | WM_RBUTTONUP | WM_MOUSEWHEEL => {
            handle_pointer(msg, wparam, lparam);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_MIRROR_STATE => {
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            LRESULT(0)
        }
        WM_SIZE => {
            let mut rc = RECT::default();
            unsafe { let _ = GetClientRect(hwnd, &mut rc); }
            let vw = rc.right.max(2);
            let vh = (rc.bottom - TOOLBAR_H).max(2);
            VIEW_W.store(vw as u32, Ordering::Relaxed);
            VIEW_H.store(vh as u32, Ordering::Relaxed);
            let child = VIDEO_HWND.load(Ordering::Acquire);
            if child != 0 {
                unsafe { let _ = MoveWindow(HWND(child as *mut _), 0, 0, vw, vh, true); }
            }
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_parent(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_RBUTTONUP | WM_MOUSEWHEEL => {
            handle_pointer(msg, wparam, lparam);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if TOUCH_DOWN.load(Ordering::Relaxed) {
                handle_pointer(msg, wparam, lparam);
            } else if let Some(peer) = active_device() {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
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
            if let Some(peer) = active_device()
                && let Some(ch) = char::from_u32(wparam.0 as u32)
                && !ch.is_control()
            {
                core_svc::send_mirror_input(peer, MirrorInput::Text { text: ch.to_string() });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            OPEN_HWND.store(0, Ordering::Release);
            VIDEO_HWND.store(0, Ordering::Release);
            GPU_ACTIVE.store(false, Ordering::Release);
            core_svc::set_mirror_hwnd(None);
            if let Some(rt) = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take() {
                rt.alive.store(false, Ordering::Release);
                *rt.sink.audio.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let _ = rt.video_tx.try_send(VideoMsg::End);
                core_svc::stop_mirror(rt.device);
            }
            *LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
