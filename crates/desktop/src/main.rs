// Release builds are GUI-subsystem so double-clicking the exe opens no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;
mod motion;
mod state;
mod theme;
mod view;
mod widgets;

use aerodrop_core::service::{Event, Service, ServiceConfig, ServiceHandle};
use anyhow::Result;
use clap::Parser;
use gpui::prelude::*;
use gpui::{
    px, size, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds, WindowOptions,
};
use gpui_platform::application;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Parser, Debug)]
#[command(name = "aerodrop", version, about = "aerodrop desktop")]
struct Opts {
    /// Config directory (identity, trusted devices, downloads, UI prefs).
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// Print the pairing URI to stdout once, then keep running.
    #[arg(long)]
    print_pairing_uri: bool,
    /// Pre-fill the send queue with this existing path (screenshot staging).
    #[arg(long = "demo-queue", hide = true)]
    demo_queue: Vec<PathBuf>,
    /// Listen port (0 = ephemeral; used by tests to avoid clashing with a running instance).
    #[arg(long, hide = true, default_value_t = 47820)]
    port: u16,
}

fn default_config_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("aerodrop");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join("aerodrop");
        }
    }
    PathBuf::from("aerodrop")
}

/// Default receive folder: Windows Downloads\aerodrop, with fallbacks.
fn resolve_downloads_dir(config_dir: &std::path::Path) -> PathBuf {
    if let Some(dl) = dirs::download_dir() {
        return dl.join("aerodrop");
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile).join("Downloads").join("aerodrop");
        }
    }
    config_dir.join("downloads")
}

fn device_name() -> String {
    if let Ok(v) = std::env::var("COMPUTERNAME") {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    if let Ok(v) = std::env::var("HOSTNAME") {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(v) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if cfg!(target_os = "windows") {
        "Windows PC".to_string()
    } else {
        "Linux PC".to_string()
    }
}

fn main() -> Result<()> {
    let opts = Opts::parse();
    let config_dir = opts.config_dir.clone().unwrap_or_else(default_config_dir);
    let name = device_name();
    let downloads = resolve_downloads_dir(&config_dir);
    let port = opts.port;
    let print_pairing_uri = opts.print_pairing_uri;

    let (events_tx, events_rx) = mpsc::unbounded_channel::<Event>();
    let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel::<Result<ServiceHandle, String>>(1);
    let handle_slot: Arc<Mutex<Option<ServiceHandle>>> = Arc::new(Mutex::new(None));

    let thread_name = name.clone();
    let thread_config_dir = config_dir.clone();
    let thread_downloads = downloads.clone();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(r) => r,
            Err(e) => {
                let _ = handle_tx.send(Err(format!("runtime: {e}")));
                return;
            }
        };
        let mut cfg = ServiceConfig::new(&thread_name, thread_config_dir);
        cfg.port = port;
        cfg.bind = IpAddr::from([0, 0, 0, 0]);
        cfg.enable_mdns = true;
        cfg.downloads_dir = Some(thread_downloads);
        // Advertise the primary LAN address in the pairing QR (not 127.0.0.1).
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect("8.8.8.8:80").is_ok() {
                if let Ok(local) = sock.local_addr() {
                    cfg.advertise_ip = Some(local.ip());
                }
            }
        }
        match runtime.block_on(async move { Service::start(cfg, events_tx).await }) {
            Ok(h) => {
                let _ = handle_tx.send(Ok(h));
                runtime.block_on(std::future::pending::<()>());
            }
            Err(e) => {
                let _ = handle_tx.send(Err(format!("{e:#}")));
            }
        }
    });

    let demo_queue = opts.demo_queue.clone();
    let app_name = name.clone();
    let slot_after = handle_slot.clone();
    let ui_config_dir = config_dir.clone();

    application().run(move |cx| {
        let prefs = theme::UiPrefs::load(&ui_config_dir);
        cx.set_window_appearance(prefs.theme.window_appearance_override());

        let bounds = Bounds::centered(None, size(px(980.), px(660.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(800.), px(560.))),
                window_background: if cfg!(target_os = "windows") {
                    WindowBackgroundAppearance::MicaBackdrop
                } else {
                    WindowBackgroundAppearance::Opaque
                },
                titlebar: Some(TitlebarOptions {
                    title: Some("aerodrop".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    view::AeroApp::new(
                        handle_rx,
                        handle_slot.clone(),
                        events_rx,
                        app_name.clone(),
                        ui_config_dir.clone(),
                        downloads.clone(),
                        print_pairing_uri,
                        demo_queue.clone(),
                        prefs.theme,
                        window,
                        cx,
                    )
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });

    if let Ok(mut guard) = slot_after.lock() {
        if let Some(h) = guard.take() {
            h.shutdown();
        }
    }
    let _ = std::io::stdout().flush();
    Ok(())
}
