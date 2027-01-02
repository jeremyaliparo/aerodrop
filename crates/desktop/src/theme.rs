use aerodrop_core::{OrganizeMode, ReceiveMode};
use gpui::{rgba, Hsla, Rgba, WindowAppearance};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeMode {
    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Dark,
            Self::Dark => Self::Light,
            Self::Light => Self::System,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "Auto",
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }

    pub fn is_dark(self, system: WindowAppearance) -> bool {
        match self {
            Self::Dark => true,
            Self::Light => false,
            Self::System => matches!(system, WindowAppearance::Dark | WindowAppearance::VibrantDark),
        }
    }

    pub fn window_appearance_override(self) -> Option<WindowAppearance> {
        match self {
            Self::System => None,
            Self::Dark => Some(WindowAppearance::Dark),
            Self::Light => Some(WindowAppearance::Light),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub last_update_check_secs: u64,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default = "default_true")]
    pub desktop_notifications: bool,
    #[serde(default)]
    pub downloads_dir: Option<PathBuf>,
    #[serde(default)]
    pub organize_mode: OrganizeMode,
    #[serde(default)]
    pub receive_mode: ReceiveMode,
    #[serde(default)]
    pub advertise_ip: Option<String>,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            auto_check_updates: true,
            last_update_check_secs: 0,
            close_to_tray: true,
            desktop_notifications: true,
            downloads_dir: None,
            organize_mode: OrganizeMode::Flat,
            receive_mode: ReceiveMode::Everyone,
            advertise_ip: None,
        }
    }
}

impl UiPrefs {
    fn path(config_dir: &Path) -> std::path::PathBuf {
        config_dir.join("ui_prefs.json")
    }

    pub fn load(config_dir: &Path) -> Self {
        let p = Self::path(config_dir);
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_dir: &Path) {
        let _ = std::fs::create_dir_all(config_dir);
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(Self::path(config_dir), json);
        }
    }
}

/// Complete semantic color palette for Aero Obsidian (Dark) & Aero Alabaster (Light).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Palette {
    pub is_dark: bool,
    pub bg_canvas: Rgba,
    pub bg_surface: Rgba,
    pub bg_surface_solid: Rgba,
    pub bg_elevated: Rgba,
    pub bg_subtle: Rgba,
    pub bg_hover: Rgba,
    pub border_subtle: Rgba,
    pub border_strong: Rgba,
    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    pub text_muted: Rgba,
    pub accent_primary: Rgba,
    pub accent_hover: Rgba,
    pub accent_cyan: Rgba,
    pub accent_soft: Rgba,
    pub status_online: Rgba,
    pub status_online_soft: Rgba,
    pub status_warning: Rgba,
    pub status_warning_soft: Rgba,
    pub status_danger: Rgba,
    pub status_danger_soft: Rgba,
    pub track: Rgba,
    pub scrim: Rgba,
    pub titlebar_border: Rgba,
    pub spark_line: Hsla,
    pub spark_fill: Hsla,
}

impl Palette {
    /// Aero Obsidian (Dark) — translucent surfaces designed to float over Windows 11 Mica.
    pub fn obsidian() -> Self {
        Self {
            is_dark: true,
            bg_canvas: rgba(0x0A0E17D8),
            bg_surface: rgba(0x111827CC),
            bg_surface_solid: rgba(0x111827FF),
            bg_elevated: rgba(0x182134F5),
            bg_subtle: rgba(0x0F172AB8),
            bg_hover: rgba(0x1E293BCC),
            border_subtle: rgba(0x94A3B826),
            border_strong: rgba(0x94A3B847),
            text_primary: rgba(0xF1F5F9FF),
            text_secondary: rgba(0xCBD5E1FF),
            text_muted: rgba(0x94A3B8FF),
            accent_primary: rgba(0x3B82F6FF),
            accent_hover: rgba(0x2563EBFF),
            accent_cyan: rgba(0x22D3EEFF),
            accent_soft: rgba(0x3B82F629),
            status_online: rgba(0x22C55EFF),
            status_online_soft: rgba(0x22C55E29),
            status_warning: rgba(0xF59E0BFF),
            status_warning_soft: rgba(0xF59E0B29),
            status_danger: rgba(0xEF4444FF),
            status_danger_soft: rgba(0xEF444426),
            track: rgba(0x94A3B82B),
            scrim: rgba(0x030712AD),
            titlebar_border: rgba(0x94A3B81F),
            spark_line: rgba(0x22D3EEFF).into(),
            spark_fill: rgba(0x22D3EE33).into(),
        }
    }

    /// Aero Alabaster (Light) — crisp daylight glass layered gently over Mica.
    pub fn alabaster() -> Self {
        Self {
            is_dark: false,
            bg_canvas: rgba(0xEEF2F7D8),
            bg_surface: rgba(0xFFFFFFDC),
            bg_surface_solid: rgba(0xFFFFFFFF),
            bg_elevated: rgba(0xFFFFFFFA),
            bg_subtle: rgba(0xF1F5F9E0),
            bg_hover: rgba(0xE2E8F0B8),
            border_subtle: rgba(0x0F172A1A),
            border_strong: rgba(0x0F172A33),
            text_primary: rgba(0x0F172AFF),
            text_secondary: rgba(0x334155FF),
            text_muted: rgba(0x64748BFF),
            accent_primary: rgba(0x2563EBFF),
            accent_hover: rgba(0x1D4ED8FF),
            accent_cyan: rgba(0x0891B2FF),
            accent_soft: rgba(0x2563EB1C),
            status_online: rgba(0x16A34AFF),
            status_online_soft: rgba(0x16A34A1F),
            status_warning: rgba(0xB45309FF),
            status_warning_soft: rgba(0xD977061F),
            status_danger: rgba(0xDC2626FF),
            status_danger_soft: rgba(0xDC26261A),
            track: rgba(0x0F172A17),
            scrim: rgba(0x0F172A6B),
            titlebar_border: rgba(0x0F172A14),
            spark_line: rgba(0x2563EBFF).into(),
            spark_fill: rgba(0x2563EB26).into(),
        }
    }

    pub fn for_mode(mode: ThemeMode, system: WindowAppearance) -> Self {
        if mode.is_dark(system) {
            Self::obsidian()
        } else {
            Self::alabaster()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_cycle_and_prefs_roundtrip() {
        assert_eq!(ThemeMode::System.next(), ThemeMode::Dark);
        assert_eq!(ThemeMode::Dark.next(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.next(), ThemeMode::System);

        assert!(ThemeMode::Dark.is_dark(WindowAppearance::Light));
        assert!(!ThemeMode::Light.is_dark(WindowAppearance::Dark));
        assert!(ThemeMode::System.is_dark(WindowAppearance::Dark));
        assert!(!ThemeMode::System.is_dark(WindowAppearance::Light));

        let td = tempfile::tempdir().unwrap();
        let prefs = UiPrefs {
            theme: ThemeMode::Dark,
            auto_check_updates: false,
            last_update_check_secs: 1_700_000_000,
            close_to_tray: false,
            desktop_notifications: false,
            downloads_dir: Some(PathBuf::from("D:/Drops")),
            organize_mode: OrganizeMode::ByDevice,
            receive_mode: ReceiveMode::PairedOnly,
            advertise_ip: Some("100.64.0.5".into()),
        };
        prefs.save(td.path());
        let loaded = UiPrefs::load(td.path());
        assert_eq!(loaded.theme, ThemeMode::Dark);
        assert!(!loaded.auto_check_updates);
        assert_eq!(loaded.last_update_check_secs, 1_700_000_000);
        assert!(!loaded.close_to_tray);
        assert!(!loaded.desktop_notifications);
        assert_eq!(loaded.downloads_dir, Some(PathBuf::from("D:/Drops")));
        assert_eq!(loaded.organize_mode, OrganizeMode::ByDevice);
        assert_eq!(loaded.receive_mode, ReceiveMode::PairedOnly);
        assert_eq!(loaded.advertise_ip.as_deref(), Some("100.64.0.5"));

        // Legacy prefs file without updater or tray fields defaults opt-out booleans to true.
        std::fs::write(UiPrefs::path(td.path()), r#"{"theme":"light"}"#).unwrap();
        let legacy = UiPrefs::load(td.path());
        assert_eq!(legacy.theme, ThemeMode::Light);
        assert!(legacy.auto_check_updates);
        assert_eq!(legacy.last_update_check_secs, 0);
        assert!(legacy.close_to_tray);
        assert!(legacy.desktop_notifications);
        assert!(legacy.downloads_dir.is_none());
        assert_eq!(legacy.organize_mode, OrganizeMode::Flat);
        assert_eq!(legacy.receive_mode, ReceiveMode::Everyone);
        assert!(legacy.advertise_ip.is_none());
    }
}
