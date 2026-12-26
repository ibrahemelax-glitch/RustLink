// SPDX-License-Identifier: GPL-3.0-or-later
//! Rust Link: ultra-light pure-Rust Windows companion for LinkLite / NectarLink phones.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core_svc;
mod settings;
mod ui;
mod win;

use std::path::{Path, PathBuf};

use nectarlink_core::DeviceId;
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, TranslateMessage};

#[derive(Debug, Default)]
struct CliArgs {
    minimized: bool,
    open_pair: bool,
    open_settings: bool,
    open_mirror: bool,
    send_to: Option<DeviceId>,
    send_files: Vec<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut out = CliArgs::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--minimized" => out.minimized = true,
            "--pair" => out.open_pair = true,
            "--settings" => out.open_settings = true,
            "--mirror" => out.open_mirror = true,
            "--send-to" => {
                if let Some(id_s) = it.next() {
                    out.send_to = id_s.parse::<DeviceId>().ok();
                }
                for p in it.by_ref() {
                    out.send_files.push(PathBuf::from(p));
                }
            }
            "--send" => {
                for p in it.by_ref() {
                    out.send_files.push(PathBuf::from(p));
                }
            }
            _ => {}
        }
    }
    out
}

fn write_launch_request(data_dir: &Path, args: &CliArgs) {
    let req = serde_json::json!({
        "pair": args.open_pair,
        "settings": args.open_settings,
        "mirror": args.open_mirror,
        "send_to": args.send_to.map(|d| d.to_string()),
        "files": args.send_files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
    });
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(data_dir.join("launch.json"), req.to_string());
}

pub fn drain_launch_request(data_dir: &Path) {
    let path = data_dir.join("launch.json");
    let Ok(raw) = std::fs::read_to_string(&path) else { return };
    let _ = std::fs::remove_file(&path);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else { return };
    if val.get("pair").and_then(|v| v.as_bool()).unwrap_or(false) {
        ui::qr_win::open();
    }
    if val.get("settings").and_then(|v| v.as_bool()).unwrap_or(false) {
        ui::settings_win::open();
    }
    if val.get("mirror").and_then(|v| v.as_bool()).unwrap_or(false)
        && let Some(dev) = core_svc::snapshot().primary_online()
    {
        ui::mirror_win::open(dev.id, &dev.name);
    }
    if let Some(files) = val.get("files").and_then(|v| v.as_array()) {
        let paths: Vec<PathBuf> = files
            .iter()
            .filter_map(|v| v.as_str().map(PathBuf::from))
            .collect();
        if !paths.is_empty() {
            let peer = val
                .get("send_to")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<DeviceId>().ok());
            core_svc::send_files(peer, paths);
        }
    }
}

fn init_logging(data_dir: &Path) {
    let _ = std::fs::create_dir_all(data_dir);
    let log_path = data_dir.join("rustlink.log");
    let too_big = std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 2 * 1024 * 1024);
    let file_opt = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(too_big)
        .append(!too_big)
        .open(&log_path)
        .ok();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if let Some(file) = file_opt {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    }
}

fn main() {
    let args = parse_args();
    let data_dir = settings::default_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    init_logging(&data_dir);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "starting Rust Link");

    let instance = match win::single_instance::acquire(&data_dir) {
        Ok(win::single_instance::Instance::Primary(p)) => p,
        Ok(win::single_instance::Instance::Secondary) => {
            if args.open_pair || args.open_settings || args.open_mirror || !args.send_files.is_empty() {
                write_launch_request(&data_dir, &args);
            } else {
                let wake_args = CliArgs { open_settings: true, ..Default::default() };
                write_launch_request(&data_dir, &wake_args);
            }
            win::single_instance::wake(&data_dir);
            return;
        }
        Err(e) => {
            tracing::error!(error = %e, "single instance error");
            return;
        }
    };

    settings::init(settings::Settings::load(&data_dir));
    if let Err(e) = core_svc::init(data_dir.clone()) {
        tracing::error!(error = %e, "failed to initialize core service");
        return;
    }

    let tray_hwnd = match ui::tray::create() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(error = %e, "failed to create tray window");
            return;
        }
    };

    // Leak primary instance handle for process lifetime to watch second launches.
    let static_inst: &'static win::single_instance::PrimaryInstance = Box::leak(Box::new(instance));
    let tray_raw = tray_hwnd.0 as isize;
    static_inst.watch(move || {
        // SAFETY: dispatch to the tray window's UI thread so windows are created safely.
        #[allow(unsafe_code)]
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(windows::Win32::Foundation::HWND(tray_raw as *mut _)),
                core_svc::WM_APP_LAUNCH,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    });

    if args.open_pair {
        ui::qr_win::open();
    } else if args.open_mirror {
        if let Some(dev) = core_svc::snapshot().primary_online() {
            ui::mirror_win::open(dev.id, &dev.name);
        }
    } else if args.open_settings || (!args.minimized && args.send_files.is_empty()) {
        ui::settings_win::open();
    }
    if !args.send_files.is_empty() {
        core_svc::send_files(args.send_to, args.send_files);
    }

    // Standard lightweight Win32 message loop (~0% CPU idle).
    // SAFETY: runs the owning thread's Windows message loop until WM_QUIT.
    #[allow(unsafe_code)]
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    core_svc::shutdown();
}
