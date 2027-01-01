use crate::state::{AppState, OfferInfo};
use aerodrop_core::service::{Direction, Event, ServiceHandle};
use gpui::prelude::*;
use gpui::{
    div, img, relative, rgb, Context, Div, ExternalPaths, FontWeight, Image, ImageFormat, Window,
};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const BG: u32 = 0xF4F6FB;
const CARD: u32 = 0xFFFFFF;
const BORDER: u32 = 0xE2E6EF;
const TEXT: u32 = 0x1B1F2A;
const MUTED: u32 = 0x475569;
const AMBER: u32 = 0xB45309;
const ACCENT: u32 = 0x2563EB;
const ACCENT_HOVER: u32 = 0x1D4ED8;
const GREEN: u32 = 0x16A34A;
const OFFLINE: u32 = 0xDC2626;
const DISABLED_BG: u32 = 0xF3F4F6;
const DISABLED_TEXT: u32 = 0x6B7280;
const TRACK: u32 = 0xE5E9F2;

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
    state: AppState,
    handle: Option<ServiceHandle>,
    handle_slot: Arc<Mutex<Option<ServiceHandle>>>,
    handle_rx: Option<std::sync::mpsc::Receiver<Result<ServiceHandle, String>>>,
    events_rx: mpsc::UnboundedReceiver<Event>,
    device_name: String,
    downloads: PathBuf,
    listening_addr: Option<String>,
    print_pairing_uri: bool,
    printed_uri: bool,
    startup_error: Option<String>,
    qr_image: Option<Arc<Image>>,
    qr_uri_cached: String,
}

impl AeroApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        handle_rx: std::sync::mpsc::Receiver<Result<ServiceHandle, String>>,
        handle_slot: Arc<Mutex<Option<ServiceHandle>>>,
        events_rx: mpsc::UnboundedReceiver<Event>,
        device_name: String,
        downloads: PathBuf,
        print_pairing_uri: bool,
        demo_queue: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut state = AppState::new();
        if !demo_queue.is_empty() {
            state.add_paths(demo_queue);
        }
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            let updated = this.update(cx, |this, cx| {
                this.poll_all();
                cx.notify();
            });
            if updated.is_err() {
                break;
            }
        })
        .detach();
        Self {
            state,
            handle: None,
            handle_slot,
            handle_rx: Some(handle_rx),
            events_rx,
            device_name,
            downloads,
            listening_addr: None,
            print_pairing_uri,
            printed_uri: false,
            startup_error: None,
            qr_image: None,
            qr_uri_cached: String::new(),
        }
    }

    fn toast(&mut self, msg: String) {
        self.state.toast(msg, Instant::now());
    }

    fn poll_all(&mut self) {
        if let Some(rx) = self.handle_rx.take() {
            match rx.try_recv() {
                Ok(Ok(h)) => {
                    self.listening_addr = Some(h.local_addr().to_string());
                    self.state.listening = Some(h.local_addr());
                    self.state.trusted = h.trusted();
                    self.state.peers = h.peers();
                    self.state.qr = Some(h.pairing_qr());
                    if self.print_pairing_uri && !self.printed_uri {
                        println!("pairing_uri={}", h.pairing_qr().uri);
                        let _ = std::io::stdout().flush();
                        self.printed_uri = true;
                    }
                    if let Ok(mut slot) = self.handle_slot.lock() {
                        *slot = Some(h.clone());
                    }
                    self.handle = Some(h);
                }
                Ok(Err(e)) => {
                    self.startup_error = Some(e);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.handle_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if self.handle.is_none() && self.startup_error.is_none() {
                        self.startup_error = Some("service background thread died".to_string());
                    }
                }
            }
        }
        let now = Instant::now();
        while let Ok(ev) = self.events_rx.try_recv() {
            self.state.apply_event(ev, now);
        }
        self.state.tick(now);
    }

    fn ensure_qr_image(&mut self) {
        let Some(qr) = &self.state.qr else { return };
        if qr.uri == self.qr_uri_cached && self.qr_image.is_some() {
            return;
        }
        let Ok(code) = qrcode::QrCode::new(qr.uri.as_bytes()) else {
            return;
        };
        let rendered = code
            .render::<image::Luma<u8>>()
            .module_dimensions(8, 8)
            .build();
        let dyn_img = image::DynamicImage::ImageLuma8(rendered);
        let mut bytes = Vec::new();
        if dyn_img
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .is_ok()
        {
            self.qr_image = Some(Arc::new(Image::from_bytes(ImageFormat::Png, bytes)));
            self.qr_uri_cached = qr.uri.clone();
        }
    }
}

fn card() -> Div {
    div()
        .rounded_xl()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(CARD))
        .p_5()
}

fn heading(text: &str) -> Div {
    div()
        .text_lg()
        .font_weight(FontWeight::SEMIBOLD)
        .mb_2()
        .child(text.to_string())
}

fn primary_btnbase(id: impl Into<gpui::ElementId>) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .cursor_pointer()
        .rounded_lg()
        .bg(rgb(ACCENT))
        .hover(|s| s.bg(rgb(ACCENT_HOVER)))
        .px_4()
        .py_2()
        .text_color(rgb(0xFFFFFF))
}

fn secondary_base(id: impl Into<gpui::ElementId>) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .cursor_pointer()
        .rounded_lg()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(0xFFFFFF))
        .hover(|s| s.bg(rgb(0xEEF1F7)))
        .px_4()
        .py_2()
        .text_color(rgb(TEXT))
}

impl Render for AeroApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_qr_image();

        let mut root = div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Segoe UI")
            .text_base();

        // Header
        root = root.child(
            div()
                .px_6()
                .pt_5()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_end()
                        .gap_2()
                        .child(
                            div()
                                .text_2xl()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("aerodrop"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                        ),
                )
                .child(
                    div()
                        .text_color(rgb(MUTED))
                        .child(format!("Fast LAN transfers from {}", self.device_name)),
                ),
        );

        if let Some(err) = &self.startup_error {
            root =
                root.child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p_6()
                        .child(
                            card().w(gpui::px(520.)).child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("Couldn't start aerodrop"),
                                    )
                                    .child(format!("{err} — is another instance running?"))
                                    .child(div().text_color(rgb(MUTED)).child(
                                        "Close the other instance, then relaunch aerodrop.",
                                    )),
                            ),
                        ),
                );
            return root;
        }

        // Body columns
        let left = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.send_card(cx))
            .child(self.transfers_card(cx));
        let right = div()
            .w(gpui::px(400.))
            .min_h_0()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.devices_card(cx))
            .child(self.pairing_card(cx));
        root = root.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .gap_4()
                .px_6()
                .py_4()
                .child(left)
                .child(right),
        );

        // Status bar
        let mut status = div()
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(CARD))
            .px_4()
            .py_2()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .text_sm();
        let listening_text = "Listening on your network".to_string();
        status = status.child(listening_text);
        status = status.child(div().text_color(rgb(MUTED)).child(format!(
            "Downloads · {} paired device(s)",
            self.state.trusted.len()
        )));
        let downloads_path = self.downloads.clone();
        status = status.child(
            div()
                .id("open-downloads")
                .cursor_pointer()
                .rounded_md()
                .border_1()
                .border_color(rgb(BORDER))
                .bg(rgb(0xFFFFFF))
                .hover(|s| s.bg(rgb(0xEEF1F7)))
                .px_3()
                .py_1()
                .child("Open folder")
                .on_click(cx.listener(move |_, _, _, _| {
                    open_folder(&downloads_path);
                })),
        );
        root = root.child(status);

        // Toast overlay: absolutely positioned so it never shifts the layout.
        if let Some((msg, _)) = &self.state.toast {
            let msg = msg.clone();
            root = root.child(
                div()
                    .absolute()
                    .top(gpui::px(84.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .rounded_xl()
                            .border_1()
                            .border_color(rgb(BORDER))
                            .bg(rgb(0xFFFBEB))
                            .px_4()
                            .py_2()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(msg)
                            .child(
                                div()
                                    .id("toast-dismiss")
                                    .cursor_pointer()
                                    .text_color(rgb(MUTED))
                                    .child("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.toast = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        // Offer modal overlay
        if let Some(offer) = self.state.offer.clone() {
            root = root.child(modal_overlay(offer, cx));
        }

        root
    }
}

impl AeroApp {
    fn send_card(&mut self, cx: &mut Context<Self>) -> Div {
        let queue: Vec<_> = self.state.queue.clone();
        let total = self.state.queue_total();
        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(heading("Send files"))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("1 Add files  ·  2 Pick a device  ·  3 Send"),
            )
            .child(
                div()
                    .id("dropzone")
                    .rounded_lg()
                    .border_1()
                    .border_dashed()
                    .border_color(rgb(0xB9C2D4))
                    .bg(rgb(0xFAFBFE))
                    .p_5()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .child(div().child("Drop files or folders here"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child("or use the buttons below"),
                    )
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.state.add_paths(paths.0.iter().cloned().collect());
                        cx.notify();
                    })),
            );

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                primary_btnbase("add-files")
                    .child("Add files")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(paths) = rfd::FileDialog::new().pick_files() {
                            this.state.add_paths(paths);
                            cx.notify();
                        }
                    })),
            )
            .child(
                secondary_base("add-folder")
                    .child("Add folder")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            this.state.add_paths(vec![p]);
                            cx.notify();
                        }
                    })),
            );
        if !queue.is_empty() {
            actions = actions.child(div().flex_1()).child(
                secondary_base("clear-queue")
                    .child("Clear")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.clear_queue();
                        cx.notify();
                    })),
            );
        }
        col = col.child(actions);
        if !queue.is_empty() {
            col = col.child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                "{} item(s) · {}",
                queue.len(),
                fmt_bytes(total)
            )));
        }

        for (i, item) in queue.iter().enumerate() {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(item.name.clone()))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child(fmt_bytes(item.size)),
                    )
                    .child(
                        div()
                            .id(gpui::ElementId::Name(format!("remove-{i}").into()))
                            .cursor_pointer()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(BORDER))
                            .bg(rgb(0xFFFFFF))
                            .hover(|s| s.bg(rgb(0xEEF1F7)))
                            .px_2()
                            .py_1()
                            .text_sm()
                            .child("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.remove_queue(i);
                                cx.notify();
                            })),
                    ),
            );
        }
        card().child(col)
    }

    fn transfers_card(&mut self, _cx: &mut Context<Self>) -> Div {
        let now = Instant::now();
        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .child(heading("Transfers"));
        if self.state.transfers.is_empty() {
            col = col.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .child("No transfers yet. Files you send or receive show up here."),
                    ),
            );
        }
        for t in &self.state.transfers {
            let label = if t.direction == Direction::Incoming {
                format!("Receiving from {}", t.target)
            } else {
                format!("Sending to {}", t.target)
            };
            let frac = (t.percent() / 100.0) as f32;
            let (status_text, status_color) = match &t.finished {
                None => (
                    format!("{:.0}% · {:.1} MB/s", frac * 100.0, t.speed_mbps(now)),
                    MUTED,
                ),
                Some((true, _, _)) => ("Done".to_string(), GREEN),
                Some((false, msg, _)) => (format!("Failed: {msg}"), OFFLINE),
            };
            let fill_color = match &t.finished {
                Some((false, _, _)) => OFFLINE,
                _ => ACCENT,
            };
            let size_text = match t.avg_mbps() {
                Some(avg) => format!(
                    "{} / {} · avg {:.1} MB/s",
                    fmt_bytes(t.bytes),
                    fmt_bytes(t.total),
                    avg
                ),
                None => format!("{} / {}", fmt_bytes(t.bytes), fmt_bytes(t.total)),
            };
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .child(div().flex_1().child(label))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(status_color))
                                    .child(status_text),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(gpui::px(8.))
                            .rounded_full()
                            .bg(rgb(TRACK))
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(frac))
                                    .rounded_full()
                                    .bg(rgb(fill_color)),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(MUTED)).child(size_text)),
            );
        }
        // Fill remaining height so the card stretches in the column.
        card().flex_1().min_h_0().child(col)
    }

    fn devices_card(&mut self, cx: &mut Context<Self>) -> Div {
        let mut col = div().flex().flex_col().gap_3().child(heading("Devices"));
        if self.state.trusted.is_empty() {
            col = col.child(div().text_color(rgb(MUTED)).child(
                "No paired devices yet. Scan the QR code below with your phone to pair first.",
            ));
        }
        let queue_nonempty = !self.state.queue.is_empty();
        for dev in self.state.trusted.clone() {
            let online = self.state.is_online(&dev.device_id);
            let hint: Option<(String, u32)> = if !queue_nonempty {
                Some(("Add files first".to_string(), MUTED))
            } else if !online {
                Some(("Offline — will try last known address".to_string(), AMBER))
            } else {
                None
            };
            let dot_color = if online { GREEN } else { OFFLINE };
            let send_id = gpui::ElementId::Name(format!("send-{}", dev.device_id).into());
            let forget_id = gpui::ElementId::Name(format!("forget-{}", dev.device_id).into());
            let aa_id = gpui::ElementId::Name(format!("autoaccept-{}", dev.device_id).into());
            let target_id = dev.device_id.clone();
            let forget_target = dev.device_id.clone();
            let aa_target = dev.device_id.clone();
            let aa_on = dev.auto_accept;
            let aa_label_id =
                gpui::ElementId::Name(format!("autoaccept-label-{}", dev.device_id).into());
            let aa_target_label = dev.device_id.clone();

            let send_btn = if queue_nonempty && online {
                primary_btnbase(send_id.clone())
                    .child("Send")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match &this.handle {
                            Some(h) => {
                                let paths = this.state.take_queue();
                                h.send_files(target_id.clone(), paths);
                            }
                            None => this.toast("Starting…".to_string()),
                        }
                        cx.notify();
                    }))
            } else if queue_nonempty {
                // Offline but enabled: outlined secondary style (not accent blue).
                secondary_base(send_id.clone())
                    .child("Send")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match &this.handle {
                            Some(h) => {
                                let paths = this.state.take_queue();
                                h.send_files(target_id.clone(), paths);
                            }
                            None => this.toast("Starting…".to_string()),
                        }
                        cx.notify();
                    }))
            } else {
                div()
                    .id(send_id.clone())
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(0xC9CEDA))
                    .bg(rgb(DISABLED_BG))
                    .px_4()
                    .py_2()
                    .text_color(rgb(DISABLED_TEXT))
                    .child("Send")
            };

            let row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .size(gpui::px(10.))
                        .rounded_full()
                        .bg(rgb(dot_color))
                        .flex_none(),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(dev.name.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(div().text_sm().text_color(rgb(MUTED)).child(if online {
                                    "Online"
                                } else {
                                    "Offline"
                                }))
                                .child(
                                    div()
                                        .id(aa_id)
                                        .size(gpui::px(13.))
                                        .rounded(gpui::px(3.))
                                        .border_1()
                                        .border_color(rgb(if aa_on { ACCENT } else { 0xC9CEDA }))
                                        .bg(rgb(if aa_on { ACCENT } else { 0xFFFFFF }))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(if aa_on { ACCENT } else { 0xF1F5FF })))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(rgb(0xFFFFFF))
                                        .child(if aa_on { "✓" } else { "" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            match &this.handle {
                                                Some(h) => {
                                                    let _ = h.set_auto_accept(&aa_target, !aa_on);
                                                }
                                                None => this.toast("Starting…".to_string()),
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .id(aa_label_id)
                                        .px_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(rgb(MUTED))
                                        .child("auto-accept")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            match &this.handle {
                                                Some(h) => {
                                                    let _ =
                                                        h.set_auto_accept(&aa_target_label, !aa_on);
                                                }
                                                None => this.toast("Starting…".to_string()),
                                            }
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(send_btn)
                .child(
                    div()
                        .id(forget_id.clone())
                        .cursor_pointer()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(0xE7C9C9))
                        .bg(rgb(0xFFFFFF))
                        .hover(|s| s.bg(rgb(0xFEF2F2)))
                        .px_4()
                        .py_2()
                        .text_color(rgb(0xB91C1C))
                        .child("Forget")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match &this.handle {
                                Some(h) => h.remove_trusted(&forget_target),
                                None => this.toast("Starting…".to_string()),
                            }
                            cx.notify();
                        })),
                );
            // Hint on its own line under the device row when present.
            let mut cell = div().flex().flex_col().gap_1().child(row);
            if let Some((hint, hint_color)) = hint {
                cell = cell.child(div().text_xs().text_color(rgb(hint_color)).child(hint));
            }
            col = col.child(cell);
        }
        // Unpaired mDNS peers
        let trusted_ids: Vec<String> = self
            .state
            .trusted
            .iter()
            .map(|t| t.device_id.clone())
            .collect();
        for peer in self
            .state
            .peers
            .iter()
            .filter(|p| !trusted_ids.contains(&p.device_id))
        {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(MUTED)).child(peer.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Scan the QR code to pair"),
                    ),
            );
        }
        card().child(col)
    }

    fn pairing_card(&mut self, cx: &mut Context<Self>) -> Div {
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .flex_1()
            .child(div().w_full().child(heading("Pair a device")));
        // Push QR block toward vertical centre with a spacer above.
        col = col.child(div().flex_1());
        if let Some(image) = &self.qr_image {
            col = col.child(img(image.clone()).size(gpui::px(124.)));
        } else {
            col = col.child(div().text_color(rgb(MUTED)).child("QR unavailable"));
        }
        col = col.child(
            div()
                .text_sm()
                .text_color(rgb(MUTED))
                .child("Scan with aerodrop on your phone"),
        );
        if let Some(qr) = &self.state.qr {
            col = col.child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child(format!("LAN address: {}", qr.addr)),
            );
        }
        col = col.child(
            secondary_base("new-code")
                .child("New code")
                .on_click(cx.listener(|this, _, _, cx| {
                    match &this.handle {
                        Some(h) => {
                            let info = h.refresh_pair_token();
                            this.state.qr = Some(info);
                        }
                        None => this.toast("Starting…".to_string()),
                    }
                    cx.notify();
                })),
        );
        col = col.child(div().flex_1());
        card().flex_1().min_h_0().overflow_hidden().p_4().child(col)
    }
}

fn modal_overlay(offer: OfferInfo, cx: &mut Context<AeroApp>) -> Div {
    let tid = offer.transfer_id;
    div()
        .absolute()
        .inset_0()
        .bg(gpui::rgba(0x0F172AB3))
        .flex()
        .items_center()
        .justify_center()
        .child(
            card()
                .w(gpui::px(460.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("Incoming transfer from {}", offer.from_name)),
                        )
                        .child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                            "{} item(s) · {}",
                            offer.entries.len(),
                            fmt_bytes(offer.total_bytes)
                        ))),
                )
                .child({
                    let mut list = div().flex().flex_col().gap_1();
                    for e in offer.entries.iter().take(8) {
                        let mut row = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().child(format!("• {}", e.rel_path)));
                        if !e.is_dir {
                            row = row.child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(MUTED))
                                    .child(fmt_bytes(e.size)),
                            );
                        }
                        list = list.child(row);
                    }
                    if offer.entries.len() > 8 {
                        list = list.child(
                            div()
                                .text_color(rgb(MUTED))
                                .child(format!("+{} more", offer.entries.len() - 8)),
                        );
                    }
                    list
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap_2()
                        .pt_3()
                        .child(secondary_base("offer-decline").child("Decline").on_click(
                            cx.listener(move |this, _, _, cx| {
                                match &this.handle {
                                    Some(h) => {
                                        h.respond_offer(tid, false);
                                        this.state.clear_offer();
                                    }
                                    None => this.toast("Starting…".to_string()),
                                }
                                cx.notify();
                            }),
                        ))
                        .child(primary_btnbase("offer-accept").child("Accept").on_click(
                            cx.listener(move |this, _, _, cx| {
                                match &this.handle {
                                    Some(h) => {
                                        h.respond_offer(tid, true);
                                        this.state.clear_offer();
                                    }
                                    None => this.toast("Starting…".to_string()),
                                }
                                cx.notify();
                            }),
                        )),
                ),
        )
}

fn open_folder(path: &PathBuf) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}
