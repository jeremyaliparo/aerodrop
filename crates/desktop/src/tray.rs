// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

use aerodrop_core::ReceiveMode;
use anyhow::{Context, Result};
use gpui::Window;
use std::sync::Arc;
use tokio::sync::mpsc;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MENU_OPEN: &str = "open";
const MENU_DOWNLOADS: &str = "downloads";
const MENU_VIS_EVERYONE: &str = "vis:everyone";
const MENU_VIS_TEN_MIN: &str = "vis:ten_min";
const MENU_VIS_PAIRED: &str = "vis:paired";
const MENU_DND: &str = "dnd";
const MENU_WEBDROP: &str = "webdrop";
const MENU_QUIT: &str = "quit";
const PREFIX_CLIP_SEND: &str = "clip_send:";
const PREFIX_CANCEL_ACTIVE: &str = "cancel_active:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayDeviceItem {
    pub device_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayState {
    pub receive_mode: ReceiveMode,
    pub dnd: bool,
    pub web_drop_active: bool,
    pub online_devices: Vec<TrayDeviceItem>,
    pub active_summary: Option<String>,
    pub active_transfer_id: Option<u64>,
}

impl Default for TrayState {
    fn default() -> Self {
        Self {
            receive_mode: ReceiveMode::Everyone,
            dnd: false,
            web_drop_active: false,
            online_devices: Vec::new(),
            active_summary: None,
            active_transfer_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    OpenDownloads,
    SetReceiveMode(ReceiveMode),
    ToggleDnd,
    SendClipboardTo(String),
    ToggleWebDrop,
    CancelTransfer(u64),
    Quit,
}

/// Owns the OS system tray icon. Must stay alive on the main thread for the
/// lifetime of the application and be dropped before self-update relaunch.
pub struct TrayController {
    tray: TrayIcon,
    last_state: TrayState,
    last_tooltip: String,
}

fn load_tray_icon() -> Result<Icon> {
    let img = image::load_from_memory(crate::icons::BRAND_PNG)
        .context("failed to decode embedded brand PNG for tray icon")?
        .into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).context("failed to build tray icon RGBA buffer")
}

fn build_menu(state: &TrayState) -> Result<Menu> {
    let menu = Menu::new();
    let open_item = MenuItem::with_id(MENU_OPEN, "Open aerodrop", true, None);
    let downloads_item = MenuItem::with_id(MENU_DOWNLOADS, "Open Downloads", true, None);
    menu.append(&open_item)?;
    menu.append(&downloads_item)?;

    if let Some(summary) = &state.active_summary {
        menu.append(&PredefinedMenuItem::separator())?;
        let status_item = MenuItem::with_id("active_status", summary, false, None);
        menu.append(&status_item)?;
        if let Some(tid) = state.active_transfer_id {
            let cancel_item = MenuItem::with_id(
                format!("{PREFIX_CANCEL_ACTIVE}{tid}"),
                "Cancel Active Transfer",
                true,
                None,
            );
            menu.append(&cancel_item)?;
        }
    }

    menu.append(&PredefinedMenuItem::separator())?;

    let vis_menu = Submenu::new("Visibility", true);
    let vis_all = CheckMenuItem::with_id(
        MENU_VIS_EVERYONE,
        "Everyone",
        true,
        state.receive_mode == ReceiveMode::Everyone,
        None,
    );
    let vis_ten = CheckMenuItem::with_id(
        MENU_VIS_TEN_MIN,
        "Everyone (10 min)",
        true,
        state.receive_mode == ReceiveMode::EveryoneTenMin,
        None,
    );
    let vis_paired = CheckMenuItem::with_id(
        MENU_VIS_PAIRED,
        "Paired only",
        true,
        state.receive_mode == ReceiveMode::PairedOnly,
        None,
    );
    vis_menu.append(&vis_all)?;
    vis_menu.append(&vis_ten)?;
    vis_menu.append(&vis_paired)?;
    menu.append(&vis_menu)?;

    let dnd_item = CheckMenuItem::with_id(
        MENU_DND,
        "Do Not Disturb (Mute offers)",
        true,
        state.dnd,
        None,
    );
    menu.append(&dnd_item)?;

    let clip_menu = Submenu::new("Send Clipboard to", true);
    if state.online_devices.is_empty() {
        let none_item = MenuItem::with_id("clip_none", "No online paired devices", false, None);
        clip_menu.append(&none_item)?;
    } else {
        for dev in &state.online_devices {
            let item = MenuItem::with_id(
                format!("{PREFIX_CLIP_SEND}{}", dev.device_id),
                &dev.name,
                true,
                None,
            );
            clip_menu.append(&item)?;
        }
    }
    menu.append(&clip_menu)?;

    let wd_label = if state.web_drop_active {
        "Stop Guest Web Drop"
    } else {
        "Start Guest Web Drop (Copy link)"
    };
    let wd_item = MenuItem::with_id(MENU_WEBDROP, wd_label, true, None);
    menu.append(&wd_item)?;

    menu.append(&PredefinedMenuItem::separator())?;
    let quit_item = MenuItem::with_id(MENU_QUIT, "Quit", true, None);
    menu.append(&quit_item)?;
    Ok(menu)
}

fn format_tooltip(state: &TrayState) -> String {
    if let Some(summary) = &state.active_summary {
        format!("aerodrop: {summary}")
    } else if state.dnd {
        "aerodrop: Do Not Disturb".to_string()
    } else if state.web_drop_active {
        "aerodrop: Web Drop active".to_string()
    } else {
        format!("aerodrop: {}", state.receive_mode.label())
    }
}

pub fn init_tray() -> Result<(TrayController, mpsc::UnboundedReceiver<TrayAction>)> {
    let icon = load_tray_icon()?;
    let initial = TrayState::default();
    let menu = build_menu(&initial)?;
    let initial_tooltip = format_tooltip(&initial);

    let (tx, rx) = mpsc::unbounded_channel();
    let tx_menu = tx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
        let id = ev.id.0.as_str();
        let action = match id {
            MENU_OPEN => Some(TrayAction::Open),
            MENU_DOWNLOADS => Some(TrayAction::OpenDownloads),
            MENU_VIS_EVERYONE => Some(TrayAction::SetReceiveMode(ReceiveMode::Everyone)),
            MENU_VIS_TEN_MIN => Some(TrayAction::SetReceiveMode(ReceiveMode::EveryoneTenMin)),
            MENU_VIS_PAIRED => Some(TrayAction::SetReceiveMode(ReceiveMode::PairedOnly)),
            MENU_DND => Some(TrayAction::ToggleDnd),
            MENU_WEBDROP => Some(TrayAction::ToggleWebDrop),
            MENU_QUIT => Some(TrayAction::Quit),
            _ if id.starts_with(PREFIX_CLIP_SEND) => {
                let dev_id = id[PREFIX_CLIP_SEND.len()..].to_string();
                if dev_id.is_empty() {
                    None
                } else {
                    Some(TrayAction::SendClipboardTo(dev_id))
                }
            }
            _ if id.starts_with(PREFIX_CANCEL_ACTIVE) => id[PREFIX_CANCEL_ACTIVE.len()..]
                .parse::<u64>()
                .ok()
                .map(TrayAction::CancelTransfer),
            _ => None,
        };
        if let Some(a) = action {
            let _ = tx_menu.send(a);
        }
    })));

    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| match ev {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            let _ = tx.send(TrayAction::Open);
        }
        _ => {}
    }));

    let tray = TrayIconBuilder::new()
        .with_id("aerodrop-tray")
        .with_tooltip(&initial_tooltip)
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .context("failed to create system tray icon")?;

    Ok((
        TrayController {
            tray,
            last_state: initial,
            last_tooltip: initial_tooltip,
        },
        rx,
    ))
}

impl TrayController {
    /// Rebuild the native tray menu or update the tooltip only when state changes.
    pub fn sync(&mut self, state: &TrayState) {
        let tooltip = format_tooltip(state);
        if tooltip != self.last_tooltip {
            let _ = self.tray.set_tooltip(Some(&tooltip));
            self.last_tooltip = tooltip;
        }
        if *state != self.last_state {
            if let Ok(menu) = build_menu(state) {
                self.tray.set_menu(Some(Box::new(menu)));
            }
            self.last_state = state.clone();
        }
    }
}

pub fn show_and_focus_window(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        if let Ok(handle) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                let hwnd = win32.hwnd.get() as *mut core::ffi::c_void;
                unsafe {
                    ShowWindow(hwnd, SW_RESTORE);
                    SetForegroundWindow(hwnd);
                }
            }
        }
    }
    window.activate_window();
}
