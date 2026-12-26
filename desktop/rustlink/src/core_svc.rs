// SPDX-License-Identifier: GPL-3.0-or-later
//! Core Tokio runtime hosting `nectarlink_core::Node`, bridging protocol events
//! to Windows clipboard, notifications, file transfers, Explorer menu, and UI windows.

#![allow(unsafe_code)]

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};

use nectarlink_core::{
    Battery, ConnectionPath, DeviceId, DeviceInfo, DeviceKind, Direction, LinkState, LocalSendPeer,
    MIRROR_HEVC, MIRROR_LISTEN, MIRROR_LISTEN_ASK, MIRROR_SCREEN, MIRROR_VIEW, MIRROR_VOLUME,
    MirrorInput, MirrorSink, MirrorStart, Node, NodeConfig, NodeEvent, Notification, PairedDevice,
    PairingEvent, PairingFailure, Platform, PowerLevel, TransferState,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::PostMessageW,
};

use crate::{
    settings,
    win::{
        self,
        clipboard::{self, Clip},
        toast::{self, Progress, Toast, ToastEvent},
    },
};

/// Custom window messages dispatched back to the Win32 UI thread.
pub const WM_APP_STATE: u32 = 0x8000 + 10;
pub const WM_APP_PAIRING: u32 = 0x8000 + 11;
pub const WM_APP_MIRROR_STATE: u32 = 0x8000 + 12;
pub const WM_APP_LAUNCH: u32 = 0x8000 + 13;

pub const TOAST_OTP_ACTION: &str = "copy_otp";
pub const TOAST_OPEN_FILE: &str = "open_file";
pub const TOAST_OPEN_DIR: &str = "open_dir";
pub const TOAST_ACCEPT_XFER: &str = "accept_xfer";
pub const TOAST_CANCEL_XFER: &str = "cancel_xfer";
const TRANSFER_GROUP: &str = "rustlink-transfer";

#[derive(Debug, Clone)]
pub enum PairingUiState {
    Idle,
    ShowingQr { uri: String },
    ConfirmSas { #[allow(dead_code)] peer: DeviceId, code: String },
    Paired { name: String },
    Failed { message: String },
}

#[derive(Debug, Clone)]
pub struct DeviceRow {
    pub id: DeviceId,
    pub name: String,
    pub model: Option<String>,
    pub link: LinkState,
    pub battery: Option<Battery>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub ready: bool,
    pub error: Option<String>,
    pub own_id: Option<DeviceId>,
    pub own_name: String,
    pub devices: Vec<DeviceRow>,
    pub localsend_peers: Vec<LocalSendPeer>,
    pub mirroring_device: Option<DeviceId>,
    pub pairing: Option<PairingUiState>,
}

impl Snapshot {
    pub fn primary_online(&self) -> Option<DeviceRow> {
        self.devices
            .iter()
            .find(|d| matches!(d.link, LinkState::Online { .. }))
            .or_else(|| self.devices.first())
            .cloned()
    }

    pub fn is_online(&self) -> bool {
        self.devices.iter().any(|d| matches!(d.link, LinkState::Online { .. }))
    }

    pub fn status_summary(&self) -> String {
        if let Some(err) = &self.error {
            return format!("Error: {err}");
        }
        if !self.ready {
            return "Starting…".into();
        }
        if let Some(dev) = self.devices.iter().find(|d| matches!(d.link, LinkState::Online { .. })) {
            let link_lbl = match dev.link {
                LinkState::Online { path: ConnectionPath::Lan, rtt_ms } => format!("LAN · {rtt_ms} ms"),
                LinkState::Online { path: ConnectionPath::Usb, rtt_ms } => format!("USB · {rtt_ms} ms"),
                LinkState::Online { path: ConnectionPath::Relay, rtt_ms } => format!("Relay · {rtt_ms} ms"),
                LinkState::Online { path: ConnectionPath::Bluetooth, .. } => "Bluetooth".into(),
                _ => "Connected".into(),
            };
            if let Some(bat) = &dev.battery {
                let chg = if bat.charging { "+" } else { "" };
                return format!("{} · {} ({}%{chg})", dev.name, link_lbl, bat.level);
            }
            return format!("{} · {link_lbl}", dev.name);
        }
        if self.devices.is_empty() {
            "No paired phone".into()
        } else {
            format!("{} offline", self.devices[0].name)
        }
    }
}

pub struct CoreService {
    pub data_dir: PathBuf,
    runtime: tokio::runtime::Runtime,
    node: OnceLock<Node>,
    snapshot: RwLock<Snapshot>,
    batteries: Mutex<HashMap<DeviceId, Battery>>,
    otp_codes: Mutex<HashMap<(DeviceId, String), String>>,
    transfer_paths: Mutex<HashMap<String, PathBuf>>,
    toasted: Mutex<HashMap<DeviceId, HashSet<String>>>,
    last_remote_clip: Mutex<Option<(String, Instant)>>,
    last_auto_otp: Mutex<Option<(String, Instant)>>,
    tray_hwnd: AtomicIsize,
    settings_hwnd: AtomicIsize,
    qr_hwnd: AtomicIsize,
    mirror_hwnd: AtomicIsize,
}

static SERVICE: OnceLock<CoreService> = OnceLock::new();

pub fn init(data_dir: PathBuf) -> std::io::Result<&'static CoreService> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("rustlink-core")
        .enable_all()
        .build()?;
    let own_name = settings::get().device_name;
    let svc = CoreService {
        data_dir: data_dir.clone(),
        runtime,
        node: OnceLock::new(),
        snapshot: RwLock::new(Snapshot { own_name, ..Default::default() }),
        batteries: Mutex::new(HashMap::new()),
        otp_codes: Mutex::new(HashMap::new()),
        transfer_paths: Mutex::new(HashMap::new()),
        toasted: Mutex::new(HashMap::new()),
        last_remote_clip: Mutex::new(None),
        last_auto_otp: Mutex::new(None),
        tray_hwnd: AtomicIsize::new(0),
        settings_hwnd: AtomicIsize::new(0),
        qr_hwnd: AtomicIsize::new(0),
        mirror_hwnd: AtomicIsize::new(0),
    };
    let svc = SERVICE.get_or_init(|| svc);

    // Start Windows toast daemon using bundled 256px Rust Link icon.
    let toast_icon = data_dir.join("rustlink-toast.png");
    let _ = win::icon::write_png(&toast_icon, 256);
    toast::set_process_id();
    toast::start(toast_icon, on_toast_event);

    // Start Windows clipboard watcher.
    clipboard::set_wanted(|| settings::get().clipboard_sync);
    clipboard::start(on_local_clipboard);

    // Boot NectarLink core node asynchronously.
    svc.runtime.spawn(async move {
        run_node(data_dir).await;
    });
    Ok(svc)
}

pub fn get() -> &'static CoreService {
    SERVICE.get().expect("CoreService not initialized")
}

pub fn try_get() -> Option<&'static CoreService> {
    SERVICE.get()
}

pub fn node() -> Option<Node> {
    try_get()?.node.get().cloned()
}

pub fn snapshot() -> Snapshot {
    get().snapshot.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_tray_hwnd(hwnd: HWND) {
    get().tray_hwnd.store(hwnd.0 as isize, Ordering::Release);
}

pub fn set_settings_hwnd(hwnd: Option<HWND>) {
    get().settings_hwnd.store(hwnd.map_or(0, |h| h.0 as isize), Ordering::Release);
}

pub fn set_qr_hwnd(hwnd: Option<HWND>) {
    get().qr_hwnd.store(hwnd.map_or(0, |h| h.0 as isize), Ordering::Release);
}

pub fn set_mirror_hwnd(hwnd: Option<HWND>) {
    get().mirror_hwnd.store(hwnd.map_or(0, |h| h.0 as isize), Ordering::Release);
}

fn post(slot: &AtomicIsize, msg: u32) {
    let raw = slot.load(Ordering::Acquire);
    if raw != 0 {
        // SAFETY: window unregisters its HWND on WM_DESTROY before freeing state.
        unsafe {
            let _ = PostMessageW(Some(HWND(raw as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

fn notify_ui_state() {
    if let Some(svc) = try_get() {
        post(&svc.tray_hwnd, WM_APP_STATE);
        post(&svc.settings_hwnd, WM_APP_STATE);
    }
}

fn notify_pairing_ui(state: PairingUiState) {
    if let Some(svc) = try_get() {
        svc.snapshot.write().unwrap_or_else(|e| e.into_inner()).pairing = Some(state);
        post(&svc.qr_hwnd, WM_APP_PAIRING);
        post(&svc.tray_hwnd, WM_APP_STATE);
        post(&svc.settings_hwnd, WM_APP_STATE);
    }
}

/// Called by `win::clipboard` whenever Rust Link writes a remote clip locally.
pub fn note_remote_clipboard(text: &str) {
    if let Some(svc) = try_get() {
        *svc.last_remote_clip.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((text.to_owned(), Instant::now()));
    }
}

fn was_just_remote_clip(text: &str) -> bool {
    let Some(svc) = try_get() else { return false };
    let guard = svc.last_remote_clip.lock().unwrap_or_else(|e| e.into_inner());
    matches!(guard.as_ref(), Some((last, at)) if last == text && at.elapsed() < Duration::from_secs(3))
}

struct RustLinkPlatform;

impl Platform for RustLinkPlatform {
    fn set_clipboard(&self, text: &str) -> Result<(), String> {
        if !settings::get().clipboard_sync {
            return Ok(());
        }
        note_remote_clipboard(text);
        clipboard::write(text)
    }

    fn set_clipboard_rich(
        &self,
        text: &str,
        html: Option<&str>,
        rtf: Option<&str>,
    ) -> Result<(), String> {
        if !settings::get().clipboard_sync {
            return Ok(());
        }
        note_remote_clipboard(text);
        clipboard::write_rich(text, html, rtf)
    }

    fn set_clipboard_private(&self, text: &str) -> Result<(), String> {
        let s = settings::get();
        if !s.clipboard_sync || !s.password_sync {
            return Ok(());
        }
        note_remote_clipboard(text);
        clipboard::write_private(text)
    }

    fn clear_clipboard_private(&self, text: &str) {
        clipboard::clear_private(text);
    }

    fn set_clipboard_image(&self, mime: &str, bytes: &[u8]) -> Result<(), String> {
        let s = settings::get();
        if !s.clipboard_sync || !s.clipboard_images {
            return Ok(());
        }
        clipboard::write_received_image(mime, bytes)
    }

    fn open_link(&self, _from: &DeviceId, url: &str) -> Result<(), String> {
        win::open_url(url)
    }

    fn mirror_sink(&self, peer: &DeviceId, session: u32) -> Option<Arc<dyn MirrorSink>> {
        if session != MIRROR_SCREEN {
            return None;
        }
        crate::ui::mirror_win::create_sink(*peer)
    }
}

fn device_info(name: String) -> DeviceInfo {
    DeviceInfo {
        name,
        kind: DeviceKind::Desktop,
        os: "windows".into(),
        os_ver: "10".into(),
        model: None,
        accent: Some(0x00CE_422B),
        screen: None,
        install_id: None,
    }
}

fn compute_capabilities() -> Vec<String> {
    let mut caps = vec![
        "clip.write".into(),
        MIRROR_VIEW.into(),
        MIRROR_LISTEN.into(),
        MIRROR_LISTEN_ASK.into(),
        MIRROR_VOLUME.into(),
    ];
    if settings::get().mirror_hevc && win::h264::Decoder::supports_hardware("h265") {
        caps.push(MIRROR_HEVC.into());
    }
    caps
}

async fn run_node(data_dir: PathBuf) {
    let svc = get();
    let cfg_now = settings::get();
    let mut config =
        NodeConfig::new(&data_dir, device_info(cfg_now.device_name.clone()), env!("CARGO_PKG_VERSION"));
    config.downloads_dir = Some(cfg_now.resolved_download_dir(&data_dir));
    config.away_mode = false;
    config.capabilities = compute_capabilities();

    let node = match Node::start(config, Arc::new(RustLinkPlatform)).await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(error = %e, "failed to start Rust Link core");
            svc.snapshot.write().unwrap_or_else(|e| e.into_inner()).error = Some(e.to_string());
            notify_ui_state();
            return;
        }
    };

    let _ = node.set_clipboard_history_enabled(cfg_now.clipboard_history);
    let _ = node.set_localsend_enabled(cfg_now.localsend_enabled);

    let mut events = node.events();
    let _ = svc.node.set(node.clone());
    refresh_snapshot_from_node(&node);
    sync_send_menu(&node);
    {
        let mut snap = svc.snapshot.write().unwrap_or_else(|e| e.into_inner());
        snap.ready = true;
        snap.own_id = Some(node.device_id());
        snap.own_name = cfg_now.device_name;
    }
    notify_ui_state();

    while let Ok(event) = events.recv().await {
        handle_event(&node, event);
    }
}

fn refresh_snapshot_from_node(node: &Node) {
    let svc = get();
    let paired: Vec<PairedDevice> = node.paired_devices().unwrap_or_default();
    let bats = svc.batteries.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let devices = paired
        .into_iter()
        .map(|d| DeviceRow {
            id: d.id,
            name: d.info.name,
            model: d.info.model,
            link: d.link,
            battery: bats.get(&d.id).cloned(),
        })
        .collect();
    let ls_peers = node.localsend_peers();
    let mut snap = svc.snapshot.write().unwrap_or_else(|e| e.into_inner());
    snap.devices = devices;
    snap.localsend_peers = ls_peers;
}

pub fn sync_send_menu(node: &Node) {
    if !settings::get().send_menu_enabled {
        let _ = win::send_menu::clear();
        return;
    }
    let phones: Vec<(DeviceId, String)> = node
        .paired_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| (d.id, d.info.name))
        .collect();
    let _ = win::send_menu::write(&phones);
}

pub fn apply_settings(next: &settings::Settings) {
    let _ = win::autostart::set(
        next.autostart,
        &std::env::current_exe().unwrap_or_default(),
    );
    if let Some(n) = node() {
        let _ = n.set_clipboard_history_enabled(next.clipboard_history);
        let _ = n.set_localsend_enabled(next.localsend_enabled);
        let caps = compute_capabilities();
        get().runtime.spawn({
            let n = n.clone();
            async move {
                n.update_power(PowerLevel::NotApplicable, caps).await;
            }
        });
        sync_send_menu(&n);
        let mut snap = get().snapshot.write().unwrap_or_else(|e| e.into_inner());
        snap.own_name = next.device_name.clone();
    }
    notify_ui_state();
}

fn handle_event(node: &Node, event: NodeEvent) {
    let svc = get();
    match event {
        NodeEvent::DeviceAdded(_)
        | NodeEvent::DeviceRemoved(_)
        | NodeEvent::LinkChanged { .. }
        | NodeEvent::PeerInfoChanged { .. } => {
            refresh_snapshot_from_node(node);
            sync_send_menu(node);
            notify_ui_state();
        }
        NodeEvent::Battery { device, battery } => {
            svc.batteries.lock().unwrap_or_else(|e| e.into_inner()).insert(device, battery);
            refresh_snapshot_from_node(node);
            notify_ui_state();
        }
        NodeEvent::LocalSendChanged => {
            refresh_snapshot_from_node(node);
            notify_ui_state();
        }
        NodeEvent::Pairing(pe) => match pe {
            PairingEvent::SasCode { peer, code } => {
                notify_pairing_ui(PairingUiState::ConfirmSas { peer, code });
            }
            PairingEvent::Paired(dev) => {
                refresh_snapshot_from_node(node);
                sync_send_menu(node);
                notify_pairing_ui(PairingUiState::Paired { name: dev.info.name });
            }
            PairingEvent::Failed(reason) => {
                let message = match reason {
                    PairingFailure::Rejected => "Pairing code rejected.".into(),
                    PairingFailure::Declined => "Declined on the phone.".into(),
                    PairingFailure::Expired => "Pairing code expired. Try again.".into(),
                    PairingFailure::Unreachable => "Could not reach phone on this network.".into(),
                    PairingFailure::NotPairing => "Open Rust Link on your phone to pair.".into(),
                    PairingFailure::Other(s) => s,
                };
                notify_pairing_ui(PairingUiState::Failed { message });
            }
        },
        NodeEvent::NotificationsReset { device, items } => {
            let live_keys: HashSet<String> = items.iter().map(|n| n.key.clone()).collect();
            let mut toasted = svc.toasted.lock().unwrap_or_else(|e| e.into_inner());
            let prev = toasted.entry(device).or_default();
            let dev_s = device.to_string();
            for stale in prev.iter().filter(|k| !live_keys.contains(*k)).cloned().collect::<Vec<_>>() {
                toast::remove(&dev_s, &stale);
                prev.remove(&stale);
            }
        }
        NodeEvent::NotificationPosted { device, notification } => {
            show_notification_toast(device, notification);
        }
        NodeEvent::NotificationRemoved { device, key } => {
            toast::remove(&device.to_string(), &key);
            svc.otp_codes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(device, key.clone()));
            if let Some(set) = svc.toasted.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&device) {
                set.remove(&key);
            }
        }
        NodeEvent::Transfer(t) => {
            handle_transfer_toast(&t);
        }
        NodeEvent::Mirroring { device, session, on } if session == MIRROR_SCREEN => {
            svc.snapshot.write().unwrap_or_else(|e| e.into_inner()).mirroring_device =
                on.then_some(device);
            post(&svc.mirror_hwnd, WM_APP_MIRROR_STATE);
            notify_ui_state();
        }
        _ => {}
    }
}

fn show_notification_toast(device: DeviceId, n: Notification) {
    let s = settings::get();
    if !s.notifications_enabled {
        return;
    }
    let svc = get();
    let title = n.title.clone().unwrap_or_else(|| n.app_name.clone());
    let body = n.text.clone().unwrap_or_default();

    let combined = format!("{title}\n{body}");
    let detected_otp = nectarlink_core::otp::one_time_code(&body)
        .or_else(|| nectarlink_core::otp::one_time_code(&combined));

    let mut actions = Vec::new();
    if let Some(code) = &detected_otp {
        svc.otp_codes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((device, n.key.clone()), code.clone());
        actions.push((TOAST_OTP_ACTION.to_owned(), format!("Copy {code}")));
        if s.auto_copy_otp {
            let should_copy = {
                let mut last = svc.last_auto_otp.lock().unwrap_or_else(|e| e.into_inner());
                let dup = matches!(last.as_ref(), Some((prev, at)) if prev == code && at.elapsed() < Duration::from_secs(30));
                if !dup {
                    *last = Some((code.clone(), Instant::now()));
                }
                !dup
            };
            if should_copy {
                let _ = clipboard::write(code);
            }
        }
    }

    let mut reply = None;
    for a in &n.actions {
        if a.reply && reply.is_none() {
            reply = Some((a.id.clone(), a.title.clone()));
        } else if actions.len() < 4 {
            actions.push((a.id.clone(), a.title.clone()));
        }
    }

    let phone_name = snapshot()
        .devices
        .into_iter()
        .find(|d| d.id == device)
        .map_or_else(|| "Phone".into(), |d| d.name);

    svc.toasted
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(device)
        .or_default()
        .insert(n.key.clone());

    toast::show(Toast {
        device: device.to_string(),
        key: n.key,
        title,
        body,
        attribution: format!("{} · {phone_name}", n.app_name),
        icon: None,
        image: None,
        actions,
        reply,
        silent: n.silent,
        progress: None,
        call: false,
    });
}

fn handle_transfer_toast(t: &nectarlink_core::Transfer) {
    let svc = get();
    let label = if let Some(first) = t.names.first().filter(|_| t.names.len() == 1) {
        first.clone()
    } else if t.files == 1 {
        t.names.first().cloned().unwrap_or_else(|| "1 file".into())
    } else {
        format!("{} files", t.files)
    };
    let dir_word = match t.direction {
        Direction::Incoming => "Receiving",
        Direction::Outgoing => "Sending",
    };
    match &t.state {
        TransferState::Requested => {
            toast::show(Toast {
                device: TRANSFER_GROUP.into(),
                key: t.id.clone(),
                title: "Incoming file transfer".into(),
                body: format!("{label} ({})", fmt_bytes(t.total)),
                attribution: "Rust Link · LocalSend".into(),
                icon: None,
                image: None,
                actions: vec![
                    (TOAST_ACCEPT_XFER.into(), "Accept".into()),
                    (TOAST_CANCEL_XFER.into(), "Decline".into()),
                ],
                reply: None,
                silent: false,
                progress: None,
                call: false,
            });
        }
        TransferState::Running => {
            let ratio = (t.total > 0).then(|| t.done as f64 / t.total as f64);
            let progress = Progress {
                status: format!("{dir_word}…"),
                value: ratio,
                label: format!("{} / {}", fmt_bytes(t.done), fmt_bytes(t.total)),
            };
            toast::update_progress(TRANSFER_GROUP, &t.id, progress);
        }
        TransferState::Done { saved } => {
            let mut actions = Vec::new();
            let path = (t.direction == Direction::Incoming)
                .then(|| saved.first().cloned())
                .flatten();
            if let Some(p) = path {
                svc.transfer_paths
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(t.id.clone(), p);
                actions.push((TOAST_OPEN_FILE.into(), "Open".into()));
                actions.push((TOAST_OPEN_DIR.into(), "Show folder".into()));
            }
            toast::show(Toast {
                device: TRANSFER_GROUP.into(),
                key: t.id.clone(),
                title: if t.direction == Direction::Incoming { "Received" } else { "Sent" }.into(),
                body: label,
                attribution: "Rust Link".into(),
                icon: None,
                image: None,
                actions,
                reply: None,
                silent: false,
                progress: None,
                call: false,
            });
        }
        TransferState::Failed(reason) => {
            toast::show(Toast {
                device: TRANSFER_GROUP.into(),
                key: t.id.clone(),
                title: "Transfer failed".into(),
                body: format!("{label} — {reason:?}"),
                attribution: "Rust Link".into(),
                icon: None,
                image: None,
                actions: Vec::new(),
                reply: None,
                silent: false,
                progress: None,
                call: false,
            });
        }
        _ => {}
    }
}

fn on_local_clipboard(clip: Clip) {
    let s = settings::get();
    if !s.clipboard_sync {
        return;
    }
    let Some(n) = node() else { return };
    let target = match snapshot().primary_online() {
        Some(d) if matches!(d.link, LinkState::Online { .. }) => d.id,
        _ => return,
    };
    let rt = &get().runtime;
    match clip {
        Clip::Text { text, html, rtf } => {
            if was_just_remote_clip(&text) || text.is_empty() {
                return;
            }
            rt.spawn(async move {
                if html.is_some() || rtf.is_some() {
                    let _ = n.send_clipboard_rich(target, text, html, rtf).await;
                } else {
                    let _ = n.send_clipboard(target, text).await;
                }
            });
        }
        Clip::Image(img) if s.clipboard_images => {
            let Ok(png) = img.to_png() else { return };
            rt.spawn(async move {
                let _ = n.send_clipboard_image(target, "image/png".into(), png).await;
            });
        }
        _ => {}
    }
}

fn on_toast_event(ev: ToastEvent) {
    let Some(svc) = try_get() else { return };
    match ev {
        ToastEvent::Action { device, key, action } if device == TRANSFER_GROUP => {
            if action == TOAST_ACCEPT_XFER {
                if let Some(n) = node() {
                    n.accept_transfer(&key);
                }
                return;
            }
            if action == TOAST_CANCEL_XFER {
                if let Some(n) = node() {
                    n.cancel_transfer(&key);
                }
                return;
            }
            let path = svc.transfer_paths.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
            if let Some(p) = path {
                if action == TOAST_OPEN_FILE {
                    let _ = std::process::Command::new("explorer").arg(&p).spawn();
                } else if action == TOAST_OPEN_DIR
                    && let Some(parent) = p.parent()
                {
                    win::open_folder(parent);
                }
            }
        }
        ToastEvent::Action { device, key, action } => {
            let Ok(peer) = device.parse::<DeviceId>() else { return };
            if action == TOAST_OTP_ACTION {
                let code = svc
                    .otp_codes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(peer, key))
                    .cloned();
                if let Some(code) = code {
                    let _ = clipboard::write(&code);
                }
                return;
            }
            if let Some(n) = node() {
                svc.runtime.spawn(async move {
                    let _ = n.run_notification_action(peer, key, action, None).await;
                });
            }
        }
        ToastEvent::Reply { device, key, action, text } => {
            let Ok(peer) = device.parse::<DeviceId>() else { return };
            if let Some(n) = node() {
                svc.runtime.spawn(async move {
                    let _ = n.run_notification_action(peer, key, action, Some(text)).await;
                });
            }
        }
        ToastEvent::Dismissed { device, key } if device != TRANSFER_GROUP => {
            let Ok(peer) = device.parse::<DeviceId>() else { return };
            if let Some(n) = node() {
                svc.runtime.spawn(async move {
                    let _ = n.dismiss_notification(peer, key).await;
                });
            }
        }
        _ => {}
    }
}

pub fn start_pairing_qr() {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else {
        notify_pairing_ui(PairingUiState::Failed { message: "Core not ready yet.".into() });
        return;
    };
    svc.runtime.spawn(async move {
        match n.pairing_start_qr().await {
            Ok(uri) => notify_pairing_ui(PairingUiState::ShowingQr { uri: uri.to_uri() }),
            Err(e) => notify_pairing_ui(PairingUiState::Failed { message: e.to_string() }),
        }
    });
}

pub fn confirm_pairing(matched: bool) {
    if let Some(n) = node() {
        let _ = n.pairing_confirm(matched);
    }
}

pub fn cancel_pairing() {
    if let Some(n) = node() {
        n.pairing_cancel();
    }
    if let Some(svc) = try_get() {
        svc.snapshot.write().unwrap_or_else(|e| e.into_inner()).pairing = Some(PairingUiState::Idle);
    }
}

pub fn unpair_device(peer: DeviceId) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    svc.runtime.spawn(async move {
        let _ = n.unpair(peer).await;
        refresh_snapshot_from_node(&n);
        sync_send_menu(&n);
        notify_ui_state();
    });
}

pub fn send_files(peer: Option<DeviceId>, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    let target = peer.or_else(|| snapshot().primary_online().map(|d| d.id));
    let Some(target) = target else {
        toast::show(Toast {
            device: TRANSFER_GROUP.into(),
            key: "no-phone".into(),
            title: "No paired phone".into(),
            body: "Pair your phone before sending files.".into(),
            attribution: "Rust Link".into(),
            icon: None,
            image: None,
            actions: Vec::new(),
            reply: None,
            silent: false,
            progress: None,
            call: false,
        });
        return;
    };
    svc.runtime.spawn(async move {
        match nectarlink_core::outgoing_paths(&paths) {
            Ok(files) if !files.is_empty() => {
                if let Err(e) = n.send_files(target, files).await {
                    tracing::warn!(error = %e, "send_files failed");
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "outgoing_paths failed"),
        }
    });
}

pub fn refresh_localsend() {
    if let Some(n) = node() {
        n.refresh_localsend();
    }
}

pub fn start_mirror(peer: DeviceId) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    let s = settings::get();
    let opts = MirrorStart {
        max_size: s.mirror_max_size,
        fps: s.mirror_fps,
        bitrate: s.mirror_bitrate,
        audio: s.mirror_audio,
        session: MIRROR_SCREEN,
        app: None,
        stay_awake: s.mirror_stay_awake,
        screen_off: false,
        watch: None,
        sound_only: false,
        display: None,
    };
    svc.runtime.spawn(async move {
        if let Err(e) = n.mirror_start(peer, opts).await {
            tracing::warn!(error = %e, "mirror_start failed");
            toast::show(Toast {
                device: TRANSFER_GROUP.into(),
                key: "mirror-err".into(),
                title: "Screen mirror failed".into(),
                body: e.to_string(),
                attribution: "Rust Link".into(),
                icon: None,
                image: None,
                actions: Vec::new(),
                reply: None,
                silent: false,
                progress: None,
                call: false,
            });
        }
    });
}

pub fn stop_mirror(peer: DeviceId) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    svc.runtime.spawn(async move {
        n.mirror_stop(peer, MIRROR_SCREEN).await;
    });
}

pub fn send_mirror_input(peer: DeviceId, input: MirrorInput) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    svc.runtime.spawn(async move {
        let _ = n.mirror_input(peer, MIRROR_SCREEN, input).await;
    });
}

pub fn request_mirror_keyframe(peer: DeviceId) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    svc.runtime.spawn(async move {
        n.mirror_keyframe(peer, MIRROR_SCREEN).await;
    });
}

pub fn set_mirror_sound(peer: DeviceId, on: bool) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    svc.runtime.spawn(async move {
        let _ = n.mirror_sound(peer, on).await;
    });
}

pub fn rotate_mirror(peer: DeviceId, landscape: bool) {
    let Some(svc) = try_get() else { return };
    let Some(n) = node() else { return };
    svc.runtime.spawn(async move {
        let _ = n.mirror_rotate(peer, landscape).await;
    });
}

pub fn shutdown() {
    if let Some(svc) = try_get()
        && let Some(n) = svc.node.get().cloned()
    {
        svc.runtime.block_on(async {
            n.shutdown().await;
        });
    }
}

fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let bf = b as f64;
    if bf >= GB {
        format!("{:.2} GB", bf / GB)
    } else if bf >= MB {
        format!("{:.1} MB", bf / MB)
    } else if bf >= KB {
        format!("{:.0} KB", bf / KB)
    } else {
        format!("{b} B")
    }
}
