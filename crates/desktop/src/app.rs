use crate::state::{AppState, OfferInfo};
use aerodrop_core::service::{Direction, Event, ServiceHandle};
use egui::{
    Align, Color32, ColorImage, Frame, Layout, Margin, RichText, ScrollArea, Stroke, TextureHandle,
    TextureOptions, Vec2,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub struct AeroApp {
    handle: ServiceHandle,
    events_rx: mpsc::UnboundedReceiver<Event>,
    state: AppState,
    device_name: String,
    downloads: PathBuf,
    qr_texture: Option<TextureHandle>,
    qr_uri_cached: String,
    screenshot_path: Option<PathBuf>,
    started: Instant,
    screenshot_sent: bool,
}

impl AeroApp {
    pub fn new(
        handle: ServiceHandle,
        events_rx: mpsc::UnboundedReceiver<Event>,
        device_name: String,
        downloads: PathBuf,
        screenshot_path: Option<PathBuf>,
    ) -> Self {
        let mut state = AppState::new();
        state.listening = Some(handle.local_addr());
        state.qr = Some(handle.pairing_qr());
        state.trusted = handle.trusted();
        state.peers = handle.peers();
        Self {
            handle,
            events_rx,
            state,
            device_name,
            downloads,
            qr_texture: None,
            qr_uri_cached: String::new(),
            screenshot_path,
            started: Instant::now(),
            screenshot_sent: false,
        }
    }

    fn poll_events(&mut self) {
        let now = Instant::now();
        while let Ok(ev) = self.events_rx.try_recv() {
            self.state.apply_event(ev, now);
        }
        self.state.tick(now);
    }

    fn respond_offer(&mut self, offer: &OfferInfo, accept: bool) {
        self.handle.respond_offer(offer.transfer_id, accept);
        self.state.clear_offer();
    }

    fn ensure_qr_texture(&mut self, ctx: &egui::Context) {
        let Some(qr) = &self.state.qr else { return };
        if qr.uri == self.qr_uri_cached && self.qr_texture.is_some() {
            return;
        }
        let Ok(code) = qrcode::QrCode::new(qr.uri.as_bytes()) else {
            return;
        };
        let rendered = code
            .render::<image::Luma<u8>>()
            .module_dimensions(8, 8)
            .build();
        let (w, h) = (rendered.width(), rendered.height());
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for p in rendered.pixels() {
            let v = p[0];
            pixels.extend_from_slice(&[v, v, v, 255]);
        }
        let color = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &pixels);
        self.qr_texture = Some(ctx.load_texture("pairing-qr", color, TextureOptions::default()));
        self.qr_uri_cached = qr.uri.clone();
    }

    fn check_screenshot(&mut self, ctx: &egui::Context) {
        let shots: Vec<std::sync::Arc<ColorImage>> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| {
                    if let egui::Event::Screenshot { image, .. } = e {
                        Some(image.clone())
                    } else {
                        None
                    }
                })
                .collect()
        });
        if let Some(image) = shots.into_iter().next() {
            if let Some(path) = &self.screenshot_path {
                let (w, h) = (image.size[0] as u32, image.size[1] as u32);
                let mut buf = image::RgbaImage::new(w, h);
                for (x, y, px) in buf.enumerate_pixels_mut() {
                    let c = image[(x as usize, y as usize)];
                    let [r, g, b, a] = c.to_srgba_unmultiplied();
                    *px = image::Rgba([r, g, b, a]);
                }
                let _ = image::DynamicImage::ImageRgba8(buf).save(path);
            }
            self.handle.shutdown();
            std::process::exit(0);
        }
        if self.screenshot_path.is_some()
            && !self.screenshot_sent
            && self.started.elapsed() >= Duration::from_millis(1200)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            self.screenshot_sent = true;
        }
    }
}

fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(Color32::from_rgb(248, 248, 250))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(222, 222, 228)))
        .corner_radius(12)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.label(RichText::new(title).strong().size(16.0));
            ui.add_space(8.0);
            add(ui);
        });
}

impl eframe::App for AeroApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();
        self.check_screenshot(ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            self.handle.shutdown();
        }
        // Drag & drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            self.state.add_paths(dropped);
        }

        // Status bar (bottom)
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let listening = self
                    .state
                    .listening
                    .map(|a| {
                        let ip = if a.ip().is_unspecified() {
                            "0.0.0.0".to_string()
                        } else {
                            a.ip().to_string()
                        };
                        format!("Listening on {ip}:{}", a.port())
                    })
                    .unwrap_or_else(|| "Listening…".into());
                ui.label(listening);
                ui.separator();
                let short = match (
                    self.downloads.parent().and_then(|p| p.file_name()),
                    self.downloads.file_name(),
                ) {
                    (Some(parent), Some(last)) => format!(
                        "Downloads: …\\{}\\{}",
                        parent.to_string_lossy(),
                        last.to_string_lossy()
                    ),
                    _ => format!("Downloads: {}", self.downloads.display()),
                };
                ui.add(egui::Label::new(short).truncate());
                if ui.button("Open folder").clicked() {
                    open_folder(&self.downloads);
                }
                ui.separator();
                ui.label(format!("{} paired device(s)", self.state.trusted.len()));
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                ui.heading("AeroDrop");
                ui.label(
                    RichText::new(format!("Fast LAN transfers from {}", self.device_name))
                        .color(Color32::from_rgb(110, 110, 125)),
                );
                ui.add_space(6.0);

                if let Some((msg, _)) = &self.state.toast {
                    let msg = msg.clone();
                    Frame::new()
                        .fill(Color32::from_rgb(255, 243, 205))
                        .corner_radius(10)
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(msg);
                                if ui.button("Dismiss").clicked() {
                                    self.state.toast = None;
                                }
                            });
                        });
                    ui.add_space(8.0);
                }

                ui.columns(2, |cols| {
                    cols[0].vertical(|ui| {
                        self.send_card(ui);
                        ui.add_space(10.0);
                        self.transfers_card(ui);
                    });
                    cols[1].vertical(|ui| {
                        self.devices_card(ui);
                        ui.add_space(10.0);
                        self.pairing_card(ui);
                    });
                });
            });
        });

        self.offer_window(ctx);
        ctx.request_repaint_after(if self.state.any_active() {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(500)
        });
    }
}

impl AeroApp {
    fn send_card(&mut self, ui: &mut egui::Ui) {
        let state = &mut self.state;
        card(ui, "Send files", |ui| {
            Frame::new()
                .fill(Color32::WHITE)
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(190, 190, 205)))
                .corner_radius(10)
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("Drop files or folders here")
                                .strong()
                                .size(15.0),
                        );
                        ui.label(
                            RichText::new("or use the buttons below")
                                .color(Color32::from_rgb(120, 120, 135)),
                        );
                    });
                });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Add files").clicked() {
                    if let Some(paths) = rfd::FileDialog::new().pick_files() {
                        state.add_paths(paths);
                    }
                }
                if ui.button("Add folder").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        state.add_paths(vec![p]);
                    }
                }
                let total = state.queue_total();
                if !state.queue.is_empty() {
                    ui.label(format!("{} · {}", state.queue.len(), fmt_bytes(total)));
                }
            });
            if !state.queue.is_empty() {
                ui.add_space(6.0);
                let mut remove_idx: Option<usize> = None;
                for (i, item) in state.queue.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(&item.name);
                        ui.label(
                            RichText::new(fmt_bytes(item.size))
                                .color(Color32::from_rgb(120, 120, 135)),
                        );
                        if ui.small_button("×").clicked() {
                            remove_idx = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_idx {
                    state.remove_queue(i);
                }
                if ui.button("Clear").clicked() {
                    state.clear_queue();
                }
            }
        });
    }

    fn transfers_card(&mut self, ui: &mut egui::Ui) {
        if self.state.transfers.is_empty() {
            return;
        }
        let now = Instant::now();
        let transfers: Vec<_> = self
            .state
            .transfers
            .iter()
            .map(|t| {
                (
                    t.direction,
                    t.target.clone(),
                    t.percent(),
                    t.speed_mbps(now),
                    t.bytes,
                    t.total,
                    t.finished.clone(),
                )
            })
            .collect();
        card(ui, "Transfers", |ui| {
            for (dir, target, pct, speed, bytes, total, finished) in &transfers {
                let arrow = match dir {
                    Direction::Incoming => "←",
                    Direction::Outgoing => "→",
                };
                ui.horizontal(|ui| {
                    ui.label(format!("{arrow} {target}"));
                    ui.add(
                        egui::ProgressBar::new((*pct / 100.0) as f32)
                            .desired_width(150.0)
                            .show_percentage(),
                    );
                    match finished {
                        Some((true, _, _)) => {
                            ui.label(RichText::new("Done").color(Color32::from_rgb(30, 140, 60)));
                        }
                        Some((false, msg, _)) => {
                            ui.label(
                                RichText::new(format!("Failed: {msg}"))
                                    .color(Color32::from_rgb(200, 40, 40)),
                            );
                        }
                        None => {
                            ui.label(format!("{:.0}% · {:.1} MB/s", pct, speed));
                        }
                    }
                });
                ui.label(
                    RichText::new(format!("{} / {}", fmt_bytes(*bytes), fmt_bytes(*total)))
                        .small()
                        .color(Color32::from_rgb(120, 120, 135)),
                );
                ui.add_space(4.0);
            }
        });
    }

    fn devices_card(&mut self, ui: &mut egui::Ui) {
        let trusted: Vec<_> = self.state.trusted.clone();
        let peers: Vec<_> = self.state.peers.clone();
        let trusted_ids: Vec<String> = trusted.iter().map(|t| t.device_id.clone()).collect();
        let unpaired: Vec<_> = peers
            .iter()
            .filter(|p| !trusted_ids.contains(&p.device_id))
            .cloned()
            .collect();
        let queue_nonempty = !self.state.queue.is_empty();
        let mut send_to: Option<String> = None;
        let mut forget: Option<String> = None;
        card(ui, "Devices", |ui| {
            if trusted.is_empty() {
                ui.label(
                    RichText::new(
                        "No paired devices yet. Scan the QR code below with your phone to pair.",
                    )
                    .color(Color32::from_rgb(120, 120, 135)),
                );
            }
            for dev in &trusted {
                let online = self.state.is_online(&dev.device_id);
                ui.horizontal(|ui| {
                    let (dot, txt) = if online {
                        (Color32::from_rgb(40, 180, 80), "Online")
                    } else {
                        (Color32::from_rgb(160, 160, 170), "Offline")
                    };
                    ui.label(RichText::new("●").color(dot));
                    ui.label(RichText::new(&dev.name).strong());
                    ui.label(RichText::new(txt).color(Color32::from_rgb(120, 120, 135)));
                    if let Some(addr) = dev.last_addr {
                        ui.label(
                            RichText::new(addr.to_string())
                                .small()
                                .color(Color32::from_rgb(140, 140, 155)),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Forget").clicked() {
                            forget = Some(dev.device_id.clone());
                        }
                        let send_btn = egui::Button::new("Send").selected(false);
                        if ui.add_enabled(queue_nonempty, send_btn).clicked() {
                            send_to = Some(dev.device_id.clone());
                        }
                    });
                });
            }
            if !unpaired.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("Nearby (not paired)").small().strong());
                for p in &unpaired {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&p.name).color(Color32::from_rgb(120, 120, 135)));
                        ui.label(
                            RichText::new("Scan the QR code to pair")
                                .small()
                                .color(Color32::from_rgb(150, 150, 165)),
                        );
                    });
                }
            }
        });
        if let Some(id) = send_to {
            let paths = self.state.take_queue();
            self.handle.send_files(id, paths);
        }
        if let Some(id) = forget {
            self.handle.remove_trusted(&id);
        }
    }

    fn pairing_card(&mut self, ui: &mut egui::Ui) {
        self.ensure_qr_texture(ui.ctx());
        let qr = self.state.qr.clone();
        card(ui, "Pair a device", |ui| {
            ui.vertical_centered(|ui| {
                if let (Some(tex), Some(_qr)) = (&self.qr_texture, &qr) {
                    ui.add(
                        egui::Image::new(egui::load::SizedTexture::new(tex.id(), tex.size_vec2()))
                            .max_size(Vec2::splat(220.0)),
                    );
                } else {
                    ui.label("QR unavailable");
                }
                ui.add_space(4.0);
                ui.label("Scan with AeroDrop on your phone");
                if let Some(q) = &qr {
                    ui.label(
                        RichText::new(q.addr.to_string())
                            .small()
                            .color(Color32::from_rgb(130, 130, 145)),
                    );
                }
                if ui.button("New code").clicked() {
                    let info = self.handle.refresh_pair_token();
                    self.state.qr = Some(info);
                }
            });
        });
    }

    fn offer_window(&mut self, ctx: &egui::Context) {
        let Some(offer) = self.state.offer.clone() else {
            return;
        };
        let mut action: Option<bool> = None;
        egui::Window::new("Incoming transfer")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("Incoming transfer from {}", offer.from_name)).strong(),
                );
                ui.label(format!(
                    "{} item(s) · {}",
                    offer.entries.len(),
                    fmt_bytes(offer.total_bytes)
                ));
                if !offer.from_device_id.is_empty() {
                    ui.label(
                        RichText::new(&offer.from_device_id)
                            .small()
                            .color(Color32::from_rgb(130, 130, 145)),
                    );
                }
                ui.add_space(6.0);
                for e in offer.entries.iter().take(8) {
                    ui.label(format!("· {}", e.rel_path));
                }
                if offer.entries.len() > 8 {
                    ui.label(format!("+{} more", offer.entries.len() - 8));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Accept").clicked() {
                        action = Some(true);
                    }
                    if ui.button("Decline").clicked() {
                        action = Some(false);
                    }
                });
            });
        if let Some(accept) = action {
            self.respond_offer(&offer, accept);
        }
    }
}

fn open_folder(path: &Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}
