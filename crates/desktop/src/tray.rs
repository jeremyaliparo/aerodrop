use anyhow::{Context, Result};
use gpui::Window;
use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MENU_OPEN: &str = "open";
const MENU_DOWNLOADS: &str = "downloads";
const MENU_QUIT: &str = "quit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    OpenDownloads,
    Quit,
}

/// Owns the OS system tray icon. Must stay alive on the main thread for the
/// lifetime of the application and be dropped before self-update relaunch.
pub struct TrayController {
    _tray: TrayIcon,
}

fn load_tray_icon() -> Result<Icon> {
    let img = image::load_from_memory(crate::icons::BRAND_PNG)
        .context("failed to decode embedded brand PNG for tray icon")?
        .into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).context("failed to build tray icon RGBA buffer")
}

pub fn init_tray() -> Result<(TrayController, mpsc::UnboundedReceiver<TrayAction>)> {
    let icon = load_tray_icon()?;
    let menu = Menu::new();
    let open_item = MenuItem::with_id(MENU_OPEN, "Open aerodrop", true, None);
    let downloads_item = MenuItem::with_id(MENU_DOWNLOADS, "Open Downloads", true, None);
    let quit_item = MenuItem::with_id(MENU_QUIT, "Quit", true, None);
    menu.append(&open_item)?;
    menu.append(&downloads_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit_item)?;

    let (tx, rx) = mpsc::unbounded_channel();
    let tx_menu = tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
        let action = match ev.id.0.as_str() {
            MENU_OPEN => Some(TrayAction::Open),
            MENU_DOWNLOADS => Some(TrayAction::OpenDownloads),
            MENU_QUIT => Some(TrayAction::Quit),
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
        .with_tooltip("aerodrop")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .context("failed to create system tray icon")?;

    Ok((TrayController { _tray: tray }, rx))
}

pub fn hide_window(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
        if let Ok(handle) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                unsafe {
                    ShowWindow(win32.hwnd.get() as *mut core::ffi::c_void, SW_HIDE);
                }
                return;
            }
        }
    }
    window.minimize_window();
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
