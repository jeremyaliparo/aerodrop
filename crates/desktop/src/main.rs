// Release builds are GUI-subsystem so double-clicking the exe opens no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod state;

use aerodrop_core::service::{Event, Service, ServiceConfig, ServiceHandle};
use anyhow::Result;
use clap::Parser;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use tokio::sync::mpsc;

#[derive(Parser, Debug)]
#[command(name = "aerodrop", about = "AeroDrop desktop")]
struct Opts {
    /// Config directory (identity, trusted devices, downloads).
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// Print the pairing URI to stdout once, then keep running.
    #[arg(long)]
    print_pairing_uri: bool,
    /// After ~1.2s, save a screenshot PNG to this path and exit.
    #[arg(long)]
    screenshot: Option<PathBuf>,
    /// Pre-fill the send queue with this existing path (screenshot staging).
    #[arg(long = "demo-queue", hide = true)]
    demo_queue: Vec<PathBuf>,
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
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Windows PC".to_string())
}

fn main() -> Result<()> {
    let opts = Opts::parse();
    let config_dir = opts.config_dir.clone().unwrap_or_else(default_config_dir);
    let name = device_name();
    let downloads = resolve_downloads_dir(&config_dir);

    let (events_tx, events_rx) = mpsc::unbounded_channel::<Event>();
    let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel::<ServiceHandle>(1);
    let thread_name = name.clone();
    let thread_config_dir = config_dir.clone();
    let thread_downloads = downloads.clone();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(r) => r,
            Err(_) => return,
        };
        let mut cfg = ServiceConfig::new(&thread_name, thread_config_dir);
        cfg.port = 47820;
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
        let handle = runtime.block_on(async move { Service::start(cfg, events_tx).await });
        match handle {
            Ok(h) => {
                let _ = handle_tx.send(h);
                runtime.block_on(std::future::pending::<()>());
            }
            Err(e) => {
                eprintln!("AeroDrop service failed to start: {e:#}");
            }
        }
    });

    let handle = handle_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("service background thread died"))?;

    if opts.print_pairing_uri {
        println!("pairing_uri={}", handle.pairing_qr().uri);
        let _ = std::io::stdout().flush();
    }

    let screenshot = opts.screenshot.clone();
    let demo_queue = opts.demo_queue.clone();
    let app_name = name.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([920.0, 640.0])
            .with_min_inner_size([780.0, 560.0])
            .with_title("AeroDrop"),
        ..Default::default()
    };
    eframe::run_native(
        "AeroDrop",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::light());
            Ok(Box::new(app::AeroApp::new(
                handle, events_rx, app_name, downloads, screenshot, demo_queue,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))?;
    Ok(())
}
