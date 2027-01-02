// Release builds are GUI-subsystem so double-clicking the exe opens no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod history;
mod icons;
mod ipc;
mod motion;
mod notifications;
mod os_integration;
mod state;
mod theme;
mod tray;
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
    /// Queue one or more paths to send (used by right-click menu and CLI).
    #[arg(long = "send")]
    send: Vec<PathBuf>,
    /// Start hidden in the system tray (used by start-at-login).
    #[arg(long)]
    minimized: bool,
    /// Optional positional paths to queue for sending.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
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
    aerodrop_core::update::cleanup_old_binary_async();
    let config_dir = opts.config_dir.clone().unwrap_or_else(default_config_dir);
    let mut initial_send_paths = opts.send.clone();
    initial_send_paths.extend(opts.paths.iter().cloned());

    // Single-instance forwarding (skipped for ephemeral port 0 test runs).
    if opts.port != 0 {
        let cmd = if !initial_send_paths.is_empty() {
            ipc::IpcCommand::SendPaths(initial_send_paths.clone())
        } else {
            ipc::IpcCommand::Show
        };
        if ipc::try_forward_to_existing(&config_dir, &cmd) {
            return Ok(());
        }
    }

    let instance_mutex = Arc::new(Mutex::new(Some(os_integration::InstanceMutex::acquire())));
    let (ipc_server_slot, ipc_rx) = if opts.port != 0 {
        match ipc::start_server(&config_dir) {
            Ok((srv, rx)) => (Arc::new(Mutex::new(Some(srv))), Some(rx)),
            Err(e) => {
                eprintln!("IPC listener unavailable: {e:#}");
                (Arc::new(Mutex::new(None)), None)
            }
        }
    } else {
        (Arc::new(Mutex::new(None)), None)
    };

    let initial_prefs = theme::UiPrefs::load(&config_dir);
    let name = device_name();
    let default_downloads = resolve_downloads_dir(&config_dir);
    let downloads = initial_prefs
        .downloads_dir
        .clone()
        .unwrap_or_else(|| default_downloads.clone());
    let initial_organize_mode = initial_prefs.organize_mode;
    let initial_advertise_ip: Option<IpAddr> = initial_prefs
        .advertise_ip
        .as_deref()
        .and_then(|s| s.trim().parse::<IpAddr>().ok());
    let port = opts.port;
    let print_pairing_uri = opts.print_pairing_uri;
    let start_minimized = opts.minimized;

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
        cfg.organize_mode = initial_organize_mode;
        cfg.advertise_ip = initial_advertise_ip;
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
    let ipc_after = ipc_server_slot.clone();
    let mutex_after = instance_mutex.clone();
    let ui_config_dir = config_dir.clone();

    application()
        .with_quit_mode(gpui::QuitMode::Explicit)
        .run(move |cx| {
            let prefs = theme::UiPrefs::load(&ui_config_dir);
            cx.set_window_appearance(prefs.theme.window_appearance_override());

            let (tray_handle, tray_rx) = match tray::init_tray() {
                Ok((t, rx)) => (Some(t), Some(rx)),
                Err(e) => {
                    eprintln!("tray unavailable: {e:#}");
                    (None, None)
                }
            };
            let start_hidden = start_minimized && tray_handle.is_some();

            let bounds = Bounds::centered(None, size(px(980.), px(660.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(800.), px(560.))),
                    show: !start_hidden,
                    focus: !start_hidden,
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
                            default_downloads.clone(),
                            print_pairing_uri,
                            demo_queue.clone(),
                            initial_send_paths.clone(),
                            start_hidden,
                            prefs.clone(),
                            tray_handle,
                            tray_rx,
                            ipc_server_slot.clone(),
                            ipc_rx,
                            instance_mutex.clone(),
                            window,
                            cx,
                        )
                    })
                },
            )
            .detach_and_log_err(cx);
            if !start_hidden {
                cx.activate(true);
            }
        });

    if let Ok(mut guard) = ipc_after.lock() {
        if let Some(srv) = guard.take() {
            srv.stop();
        }
    }
    if let Ok(mut guard) = mutex_after.lock() {
        let _ = guard.take();
    }
    if let Ok(mut guard) = slot_after.lock() {
        if let Some(h) = guard.take() {
            h.shutdown_and_wait(std::time::Duration::from_secs(2));
        }
    }
    let _ = std::io::stdout().flush();
    Ok(())
}
