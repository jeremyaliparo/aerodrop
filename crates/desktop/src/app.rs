use crate::state::{AppState, OfferInfo};
use aerodrop_core::service::{Direction, Event, ServiceHandle};
use egui::{
    Color32, ColorImage, Frame, Margin, RichText, ScrollArea, Stroke, TextureHandle,
    TextureOptions, Vec2,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MUTED: Color32 = Color32::from_rgb(68, 68, 84);
const ACCENT: Color32 = Color32::from_rgb(37, 99, 235);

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

fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    if enabled {
        ui.add(
            egui::Button::new(RichText::new(text).strong().color(Color32::WHITE))
                .fill(ACCENT)
                .corner_radius(8)
                .min_size(Vec2::new(0.0, 30.0)),
        )
    } else {
        // Disabled: neutral outlined button with readable dark text.
        // Hover-only sense avoids egui's disabled fading washing out the label.
        ui.add(
            egui::Button::new(
                RichText::new(text)
                    .strong()
                    .color(Color32::from_rgb(68, 68, 84)),
            )
            .fill(Color32::from_rgb(232, 232, 238))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 162)))
            .corner_radius(8)
            .sense(egui::Sense::hover())
            .min_size(Vec2::new(0.0, 30.0)),
        )
    }
}

fn small_secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).small())
            .fill(Color32::from_rgb(240, 240, 245))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(170, 170, 185)))
            .corner_radius(6)
            .min_size(Vec2::new(0.0, 22.0)),
    )
}

fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(text)
            .fill(Color32::from_rgb(240, 240, 245))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(170, 170, 185)))
            .corner_radius(8)
            .min_size(Vec2::new(0.0, 30.0)),
    )
}

fn status_dot(ui: &mut egui::Ui, online: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
    let color = if online {
        Color32::from_rgb(34, 160, 80)
    } else {
        Color32::from_rgb(150, 60, 60)
    };
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

pub struct AeroApp {
    handle: ServiceHandle,
    events_rx: mpsc::UnboundedReceiver<Event>,
    state: AppState,
    device_name: String,
    downloads: PathBuf,
    listening_addr: String,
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
        demo_queue: Vec<PathBuf>,
    ) -> Self {
        let mut state = AppState::new();
        state.listening = Some(handle.local_addr());
        state.qr = Some(handle.pairing_qr());
        state.trusted = handle.trusted();
        state.peers = handle.peers();
        if !demo_queue.is_empty() {
            state.add_paths(demo_queue);
        }
        let listening_addr = handle.local_addr().to_string();
        Self {
            handle,
            events_rx,
            state,
            device_name,
            downloads,
            listening_addr,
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
                if let Err(e) = image::DynamicImage::ImageRgba8(buf).save(path) {
                    eprintln!("failed to save screenshot {}: {e}", path.display());
                    self.handle.shutdown();
                    std::process::exit(1);
                }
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

fn card(ui: &mut egui::Ui, title: &str, fill_rest: bool, add: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(Color32::from_rgb(248, 248, 250))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(205, 205, 215)))
        .corner_radius(12)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(16.0));
            ui.add_space(8.0);
            add(ui);
            if fill_rest {
                ui.add_space((ui.available_height() - 4.0).max(0.0));
            }
        });
}

impl eframe::App for AeroApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();
        self.check_screenshot(ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            self.handle.shutdown();
        }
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

        egui::TopBottomPanel::bottom("status")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(235, 235, 242))
                    .inner_margin(Margin {
                        left: 12,
                        right: 12,
                        top: 8,
                        bottom: 8,
                    }),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let listening = ui.label(
                        RichText::new("Listening on your network")
                            .strong()
                            .size(14.0)
                            .color(Color32::from_rgb(45, 45, 60)),
                    );
                    listening.on_hover_text(format!("Addr: {}", self.listening_addr.clone()));
                    ui.separator();
                    let dl = ui.label(
                        RichText::new("Downloads")
                            .size(14.0)
                            .color(Color32::from_rgb(45, 45, 60)),
                    );
                    dl.on_hover_text(self.downloads.display().to_string());
                    if secondary_button(ui, "Open folder").clicked() {
                        open_folder(&self.downloads);
                    }
                    ui.separator();
                    ui.label(
                        RichText::new(format!("{} paired device(s)", self.state.trusted.len()))
                            .size(14.0)
                            .color(Color32::from_rgb(45, 45, 60)),
                    );
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                ui.heading("AeroDrop");
                ui.label(
                    RichText::new(format!("Fast LAN transfers from {}", self.device_name))
                        .color(MUTED),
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
                                if secondary_button(ui, "Dismiss").clicked() {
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
        card(ui, "Send files", false, |ui| {
            ui.label(
                RichText::new("Add files, pick a device, press Send.")
                    .color(MUTED)
                    .size(13.0),
            );
            ui.add_space(6.0);
            Frame::new()
                .fill(Color32::WHITE)
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(170, 170, 185)))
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
                                .color(MUTED)
                                .size(13.0),
                        );
                    });
                });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if primary_button(ui, "Add files", true).clicked() {
                    if let Some(paths) = rfd::FileDialog::new().pick_files() {
                        state.add_paths(paths);
                    }
                }
                if secondary_button(ui, "Add folder").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        state.add_paths(vec![p]);
                    }
                }
                let total = state.queue_total();
                if !state.queue.is_empty() {
                    ui.label(format!("{} · {}", state.queue.len(), fmt_bytes(total)));
                    if secondary_button(ui, "Clear").clicked() {
                        state.clear_queue();
                    }
                }
            });
            if !state.queue.is_empty() {
                ui.add_space(6.0);
                let mut remove_idx: Option<usize> = None;
                for (i, item) in state.queue.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(&item.name);
                        ui.label(RichText::new(fmt_bytes(item.size)).color(MUTED));
                        if small_secondary_button(ui, "Remove").clicked() {
                            remove_idx = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_idx {
                    state.remove_queue(i);
                }
            }
        });
    }

    fn transfers_card(&mut self, ui: &mut egui::Ui) {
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
        card(ui, "Transfers", true, |ui| {
            if transfers.is_empty() {
                ui.label(
                    RichText::new("No transfers yet. Files you send or receive show up here.")
                        .color(MUTED),
                );
            }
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
                                    .color(Color32::from_rgb(190, 35, 35)),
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
                        .color(MUTED),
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
        card(ui, "Devices", false, |ui| {
            if trusted.is_empty() {
                ui.label(
                    RichText::new(
                        "No paired devices yet. Scan the QR code below with your phone to pair.",
                    )
                    .color(MUTED),
                );
            }
            for dev in &trusted {
                let online = self.state.is_online(&dev.device_id);
                let hint: Option<&str> = if !queue_nonempty {
                    Some("Add files first")
                } else if !online {
                    Some("Will try last known address")
                } else {
                    None
                };
                ui.horizontal_top(|ui| {
                    status_dot(ui, online);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let name_label = ui.label(RichText::new(&dev.name).strong());
                            if let Some(addr) = dev.last_addr {
                                name_label.on_hover_text(addr.to_string());
                            }
                            ui.label(if online { "Online" } else { "Offline" });
                        });
                        if let Some(hint) = hint {
                            ui.label(RichText::new(hint).size(12.5).color(MUTED));
                        }
                    });
                    // Push buttons to the right edge without a right-to-left
                    // layout (which would claim the column's full height).
                    let spacer = (ui.available_width() - 150.0).max(0.0);
                    ui.add_space(spacer);
                    let resp = primary_button(ui, "Send", queue_nonempty);
                    if resp.clicked() {
                        send_to = Some(dev.device_id.clone());
                    }
                    if queue_nonempty && !online {
                        resp.on_hover_text(
                            "Device appears offline — will try its last known address",
                        );
                    } else if queue_nonempty {
                        resp.on_hover_text("Send queued files to this device");
                    }
                    if secondary_button(ui, "Forget").clicked() {
                        forget = Some(dev.device_id.clone());
                    }
                });
                ui.add_space(4.0);
            }
            if !unpaired.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("Nearby (not paired)").small().strong());
                for p in &unpaired {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&p.name).color(MUTED));
                        ui.label(
                            RichText::new("Scan the QR code to pair")
                                .small()
                                .color(MUTED),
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
        card(ui, "Pair a device", true, |ui| {
            // Vertically centre the QR block (approx. 310 px tall) in the remaining height.
            let pad = ((ui.available_height() - 310.0) / 2.0).max(0.0);
            ui.add_space(pad);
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
                ui.label(RichText::new("Scan with AeroDrop on your phone").color(MUTED));
                if let Some(q) = &qr {
                    ui.label(
                        RichText::new(format!("LAN address: {}", q.addr))
                            .size(13.0)
                            .color(MUTED),
                    );
                }
                ui.add_space(4.0);
                if secondary_button(ui, "New code").clicked() {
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
                    ui.label(RichText::new(&offer.from_device_id).small().color(MUTED));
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
                    if primary_button(ui, "Accept", true).clicked() {
                        action = Some(true);
                    }
                    if secondary_button(ui, "Decline").clicked() {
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
