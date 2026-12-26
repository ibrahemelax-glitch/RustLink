// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent JSON settings stored in `%APPDATA%\RustLink\settings.json`.

use std::{
    path::{Path, PathBuf},
    sync::{RwLock, OnceLock},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub device_name: String,
    pub notifications_enabled: bool,
    pub auto_copy_otp: bool,
    pub clipboard_sync: bool,
    pub clipboard_images: bool,
    pub clipboard_history: bool,
    pub password_sync: bool,
    pub localsend_enabled: bool,
    pub mirror_audio: bool,
    pub mirror_hevc: bool,
    pub mirror_max_size: u32,
    pub mirror_fps: u32,
    pub mirror_bitrate: u32,
    pub mirror_stay_awake: bool,
    pub send_menu_enabled: bool,
    pub autostart: bool,
    pub download_dir: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        let host = hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Windows PC".into());
        Self {
            device_name: host,
            notifications_enabled: true,
            auto_copy_otp: true,
            clipboard_sync: true,
            clipboard_images: true,
            clipboard_history: true,
            password_sync: false,
            localsend_enabled: true,
            mirror_audio: false,
            mirror_hevc: true,
            mirror_max_size: 1280,
            mirror_fps: 30,
            mirror_bitrate: 3_000_000,
            mirror_stay_awake: false,
            send_menu_enabled: true,
            autostart: false,
            download_dir: None,
        }
    }
}

impl Settings {
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join("settings.json")
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = Self::file_path(data_dir);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str::<Self>(&raw).unwrap_or_default().sanitized()
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::file_path(data_dir);
        let tmp = data_dir.join("settings.json.tmp");
        let bytes = serde_json::to_vec_pretty(&self.clone().sanitized())
            .map_err(std::io::Error::other)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.device_name = self.device_name.trim().chars().take(64).collect();
        if self.device_name.is_empty() {
            self.device_name = Self::default().device_name;
        }
        self.mirror_max_size = match self.mirror_max_size {
            ..=960 => 960,
            961..=1280 => 1280,
            1281..=1920 => 1920,
            _ => 2560,
        };
        self.mirror_fps = match self.mirror_fps {
            ..=30 => 30,
            31..=60 => 60,
            _ => 60,
        };
        self.mirror_bitrate = self.mirror_bitrate.clamp(1_000_000, 20_000_000);
        self
    }

    pub fn resolved_download_dir(&self, data_dir: &Path) -> PathBuf {
        if let Some(custom) = self.download_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(custom);
        }
        dirs::download_dir().unwrap_or_else(|| data_dir.join("received")).join("RustLink")
    }
}

static CURRENT: OnceLock<RwLock<Settings>> = OnceLock::new();

pub fn init(settings: Settings) {
    let lock = CURRENT.get_or_init(|| RwLock::new(settings.clone()));
    *lock.write().unwrap_or_else(|e| e.into_inner()) = settings;
}

pub fn get() -> Settings {
    CURRENT
        .get_or_init(|| RwLock::new(Settings::default()))
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn update(data_dir: &Path, f: impl FnOnce(&mut Settings)) -> Settings {
    let next = {
        let lock = CURRENT.get_or_init(|| RwLock::new(Settings::default()));
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
        *guard = guard.clone().sanitized();
        guard.clone()
    };
    if let Err(e) = next.save(data_dir) {
        tracing::warn!(error = %e, "could not save settings.json");
    }
    next
}

pub fn default_data_dir() -> PathBuf {
    dirs::config_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("RustLink")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_sanitizes() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            device_name: "  My Rig  ".into(),
            mirror_fps: 144,
            mirror_bitrate: 999_999_999,
            ..Default::default()
        };
        s.save(dir.path()).unwrap();
        let loaded = Settings::load(dir.path());
        assert_eq!(loaded.device_name, "My Rig");
        assert_eq!(loaded.mirror_fps, 60);
        assert_eq!(loaded.mirror_bitrate, 20_000_000);
        let low = Settings { mirror_bitrate: 500_000, ..Default::default() }.sanitized();
        assert_eq!(low.mirror_bitrate, 1_000_000);
        assert!(!Settings::default().mirror_audio);
    }
}
