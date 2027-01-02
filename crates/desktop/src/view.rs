use crate::clipboard_guard;
use crate::history::{self, HistoryDirection, HistoryKind};
use crate::icons;
use crate::ipc::{IpcCommand, IpcServer};
use crate::motion;
use crate::notifications;
use crate::os_integration::{self, InstanceMutex};
use crate::state::{
    summarize_files, AppState, FileKind, OfferInfo, QueuedSource, TextOfferInfo, ToastKind,
};
use crate::theme::{Palette, ThemeMode, UiPrefs};
use crate::tray::{self, TrayAction, TrayController, TrayDeviceItem, TrayState};
use crate::widgets;
use aerodrop_core::service::{Direction, Event, ServiceHandle};
use aerodrop_core::{
    available_disk_space, generate_random_pin, list_network_interfaces, parse_manual_addr,
    BytesSource, NetInterfaceInfo, OrganizeMode, PairingQr, ReceiveMode, SendItem, WebDropFile,
    WebDropOptions, WebDropSource, MAX_TEXT_DROP_BYTES,
};
use aerodrop_core::update::{
    apply_staged_binary, check_for_update, download_and_verify_update, now_unix_secs,
    spawn_relaunch, UpdateCheck, UpdateError, UpdateInfo, UpdateKind, AUTO_CHECK_INTERVAL_SECS,
    RELEASES_PAGE_URL,
};
use gpui::prelude::*;
use gpui::{
    div, img, linear_color_stop, linear_gradient, px, relative, rgb, svg, uniform_list,
    AnimationExt as _, ClipboardEntry, ClipboardItem, Context, Div, ExternalPaths, FocusHandle,
    FontWeight, Image, ImageFormat, KeyDownEvent, MouseButton, SpringAnimation, Subscription,
    Window, WindowControlArea,
};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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

fn infer_device_icon(name: &str) -> &'static [u8] {
    let lower = name.to_ascii_lowercase();
    if lower.contains("tab") || lower.contains("ipad") || lower.contains("pad") {
        icons::ICON_TABLET
    } else if lower.contains("pc")
        || lower.contains("desk")
        || lower.contains("laptop")
        || lower.contains("book")
        || lower.contains("thinkpad")
        || lower.contains("windows")
    {
        icons::ICON_LAPTOP
    } else {
        icons::ICON_PHONE
    }
}

fn file_kind_icon(kind: FileKind) -> &'static [u8] {
    match kind {
        FileKind::Folder => icons::ICON_FOLDER,
        FileKind::Image => icons::ICON_IMAGE,
        FileKind::Video => icons::ICON_VIDEO,
        FileKind::Archive => icons::ICON_ARCHIVE,
        FileKind::File => icons::ICON_FILE,
    }
}

enum UpdateUiState {
    Idle,
    Checking,
    UpToDate {
        latest: String,
    },
    Available(UpdateInfo),
    Downloading {
        info: UpdateInfo,
        downloaded: u64,
        total: u64,
    },
    Installing {
        version: String,
    },
    Error {
        message: String,
        release_url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    General,
    Transfers,
    Network,
    About,
}

impl SettingsTab {
    const ALL: [Self; 4] = [Self::General, Self::Transfers, Self::Network, Self::About];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Transfers => "Transfers",
            Self::Network => "Network",
            Self::About => "About",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Transfers => "Transfers & storage",
            Self::Network => "Network & interfaces",
            Self::About => "About & updates",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Self::General => "Device identity, theme, and desktop behavior.",
            Self::Transfers => "Nearby visibility, receive folder, and file organization.",
            Self::Network => "Select the interface advertised in pairing QRs and VPN links.",
            Self::About => "Version details, updates, licenses, and shortcuts.",
        }
    }

    fn scroll_id(self) -> &'static str {
        match self {
            Self::General => "settings-scroll-general",
            Self::Transfers => "settings-scroll-transfers",
            Self::Network => "settings-scroll-network",
            Self::About => "settings-scroll-about",
        }
    }

    fn icon(self) -> &'static [u8] {
        match self {
            Self::General => icons::ICON_LAPTOP,
            Self::Transfers => icons::ICON_FOLDER,
            Self::Network => icons::ICON_GLOBE,
            Self::About => icons::ICON_DOWNLOAD,
        }
    }
}

fn organize_mode_example(mode: OrganizeMode) -> &'static str {
    match mode {
        OrganizeMode::Flat => "Downloads/photo.jpg",
        OrganizeMode::ByDevice => "Downloads/My Phone/photo.jpg",
        OrganizeMode::ByDate => "Downloads/2027-01-02/photo.jpg",
    }
}

pub struct AeroApp {
    state: AppState,
    handle: Option<ServiceHandle>,
    handle_slot: Arc<Mutex<Option<ServiceHandle>>>,
    device_name: String,
    default_device_name: String,
    config_dir: PathBuf,
    downloads: PathBuf,
    default_downloads: PathBuf,
    print_pairing_uri: bool,
    printed_uri: bool,
    startup_error: Option<String>,
    qr_image: Option<Arc<Image>>,
    qr_uri_cached: String,
    brand_image: Arc<Image>,
    pub(crate) prefs: UiPrefs,
    update_state: UpdateUiState,
    update_modal_open: bool,
    settings_open: bool,
    settings_tab: SettingsTab,
    settings_net_interfaces: Vec<NetInterfaceInfo>,
    settings_downloads_free_bytes: Option<u64>,
    legal_open: bool,
    legal_tab: u8,
    autostart_enabled: bool,
    context_menu_enabled: bool,
    tray: Option<TrayController>,
    ipc_server: Arc<Mutex<Option<IpcServer>>>,
    instance_mutex: Arc<Mutex<Option<InstanceMutex>>>,
    active_window: Option<gpui::AnyWindowHandle>,
    reopening_window: bool,
    force_quit: Arc<AtomicBool>,
    qr_open: bool,
    qr_tab: u8,
    pair_uri_draft: String,
    pair_uri_error: Option<String>,
    queue_thumbs: std::collections::HashMap<u64, Arc<Image>>,
    web_drop_open: bool,
    web_drop_qr_image: Option<Arc<Image>>,
    web_drop_url_cached: String,
    web_drop_allow_upload: bool,
    web_drop_allow_preview: bool,
    web_drop_one_time: bool,
    web_drop_pin_enabled: bool,
    web_drop_pin_code: String,
    web_drop_idle_secs: u64,
    web_drop_note_draft: String,
    rename_open: bool,
    rename_draft: String,
    rename_error: Option<String>,
    manual_ip_target_id: Option<String>,
    manual_ip_target_name: String,
    manual_ip_draft: String,
    manual_ip_error: Option<String>,
    text_send_open: bool,
    text_draft: String,
    text_target_id: Option<String>,
    text_offer_auto_accept: bool,
    telemetry_open: bool,
    forget_confirm_id: Option<String>,
    offer_auto_accept: bool,
    offer_ticker_running: bool,
    transfer_ticker_running: bool,
    toast_gen: u64,
    focus_handle: FocusHandle,
    _appearance_sub: Option<Subscription>,
}

/// Keeps the root `AeroApp` entity and window-closed observer alive while no window is open.
pub struct AeroAppHolder {
    pub _app: gpui::Entity<AeroApp>,
    pub _window_closed_sub: Subscription,
}

impl gpui::Global for AeroAppHolder {}

/// Opens the main GPUI window attached to an existing `AeroApp` entity.
pub fn open_main_window(app: gpui::Entity<AeroApp>, cx: &mut gpui::App) {
    if let Some(existing) = cx.windows().into_iter().next() {
        let _ = existing.update(cx, |_, window, cx| {
            tray::show_and_focus_window(window);
            cx.activate(true);
        });
        return;
    }
    cx.set_window_appearance(app.read(cx).prefs.theme.window_appearance_override());
    let bounds = gpui::Bounds::centered(None, gpui::size(px(980.), px(660.)), cx);
    cx.open_window(
        gpui::WindowOptions {
            window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
            window_min_size: Some(gpui::size(px(800.), px(560.))),
            show: true,
            focus: true,
            window_background: if cfg!(target_os = "windows") {
                gpui::WindowBackgroundAppearance::MicaBackdrop
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            },
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("aerodrop".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        move |window, cx| {
            app.update(cx, |a, cx| a.attach_window(window, cx));
            app.clone()
        },
    )
    .detach_and_log_err(cx);
    cx.activate(true);
}

impl AeroApp {
    pub(crate) fn has_tray(&self) -> bool {
        self.tray.is_some()
    }

    pub(crate) fn is_force_quit(&self) -> bool {
        self.force_quit.load(Ordering::Acquire)
    }

    pub fn attach_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_window = Some(window.window_handle());
        // Let GPUI close and destroy the window; `main.rs`'s `on_window_closed` decides
        // whether to quit or transition to headless tray mode on Windows.
        window.on_window_should_close(cx, |_, _| true);
        let weak_self = cx.entity().downgrade();
        let appearance_sub = window.observe_window_appearance(move |_, cx| {
            let _ = weak_self.update(cx, |_, cx| cx.notify());
        });
        self._appearance_sub = Some(appearance_sub);
        self.focus_handle.focus(window, cx);
        tray::show_and_focus_window(window);
    }

    pub fn on_window_closed_id(&mut self, closed_id: gpui::WindowId) {
        if self.active_window.map(|w| w.window_id()) == Some(closed_id) {
            self.active_window = None;
            self._appearance_sub = None;
        }
    }

    pub fn present_window(&mut self, cx: &mut Context<Self>) {
        if let Some(win) = self.active_window {
            if win
                .update(cx, |_, window, cx| {
                    tray::show_and_focus_window(window);
                    cx.activate(true);
                })
                .is_ok()
            {
                return;
            }
            self.active_window = None;
            self._appearance_sub = None;
        }
        if self.reopening_window {
            return;
        }
        self.reopening_window = true;
        let app_entity = cx.entity();
        cx.spawn(async move |this, cx| {
            #[cfg(target_os = "windows")]
            {
                let is_headless = cx.update(|cx| cx.graphical_environment().is_none());
                if is_headless {
                    let task = cx.update(|cx| {
                        cx.request_windowing(gpui::WindowingRequest::Windowed(
                            gpui::GraphicalEnvironment::detect(),
                        ))
                    });
                    let _ = task.await;
                }
            }
            cx.update(|cx| {
                open_main_window(app_entity, cx);
            });
            let _ = this.update(cx, |this, _| {
                this.reopening_window = false;
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        handle_rx: std::sync::mpsc::Receiver<Result<ServiceHandle, String>>,
        handle_slot: Arc<Mutex<Option<ServiceHandle>>>,
        mut events_rx: mpsc::UnboundedReceiver<Event>,
        device_name: String,
        config_dir: PathBuf,
        downloads: PathBuf,
        default_downloads: PathBuf,
        print_pairing_uri: bool,
        demo_queue: Vec<PathBuf>,
        initial_send_paths: Vec<PathBuf>,
        prefs: UiPrefs,
        tray: Option<TrayController>,
        tray_rx: Option<mpsc::UnboundedReceiver<TrayAction>>,
        ipc_server: Arc<Mutex<Option<IpcServer>>>,
        ipc_rx: Option<mpsc::UnboundedReceiver<IpcCommand>>,
        instance_mutex: Arc<Mutex<Option<InstanceMutex>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut state = AppState::new();
        state.receive_mode = prefs.receive_mode.persisted();
        state.history = history::load_history(&config_dir);
        let has_demo_queue = !demo_queue.is_empty();
        if has_demo_queue {
            state.add_paths(demo_queue);
        }

        let force_quit = Arc::new(AtomicBool::new(false));
        let brand_image = Arc::new(Image::from_bytes(
            ImageFormat::Png,
            icons::BRAND_PNG.to_vec(),
        ));
        let focus_handle = cx.focus_handle();

        // Zero-idle startup handoff: wakes once when the Tokio service finishes starting.
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { handle_rx.recv() })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(Ok(h)) => {
                        this.state.listening = Some(h.local_addr());
                        this.device_name = h.device_name();
                        this.state.trusted = h.trusted();
                        this.state.peers = h.peers();
                        this.state.receive_mode = h.receive_mode();
                        this.state.receive_mode_expires_at_secs = h.receive_mode_expires_at();
                        this.state.qr = Some(h.pairing_qr());
                        if this.print_pairing_uri && !this.printed_uri {
                            println!("pairing_uri={}", h.pairing_qr().uri);
                            let _ = std::io::stdout().flush();
                            this.printed_uri = true;
                        }
                        if let Ok(mut slot) = this.handle_slot.lock() {
                            *slot = Some(h.clone());
                        }
                        this.handle = Some(h);
                        this.sync_tray();
                    }
                    Ok(Err(e)) => this.startup_error = Some(e),
                    Err(_) => {
                        if this.handle.is_none() && this.startup_error.is_none() {
                            this.startup_error =
                                Some("service background thread died".to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();

        // Zero-idle event-driven loop: sleeps at 0% CPU until aerodrop-core emits an Event.
        cx.spawn(async move |this, cx| {
            while let Some(first) = events_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(ev) = events_rx.try_recv() {
                    batch.push(ev);
                }
                let updated = this.update(cx, |this, cx| {
                    let now = Instant::now();
                    let had_toast_exp = this.state.toast.as_ref().map(|(_, exp)| *exp);
                    let had_offer = this.state.offer.is_some();
                    let mut saw_refresh = false;
                    let mut pending_notifs: Vec<(String, String)> = Vec::new();
                    for ev in batch {
                        if matches!(ev, Event::PeersRefreshed) {
                            saw_refresh = true;
                        }
                        match &ev {
                            Event::Offer {
                                from_name,
                                entries,
                                total_bytes,
                                is_paired,
                                verification_code,
                                ..
                            } => {
                                let title = if *is_paired {
                                    format!("Incoming from {from_name}")
                                } else {
                                    let code = verification_code.as_deref().unwrap_or("----");
                                    format!("Nearby offer from {from_name} (Code {code})")
                                };
                                pending_notifs.push((
                                    title,
                                    format!("{} item(s) ({})", entries.len(), fmt_bytes(*total_bytes)),
                                ));
                            }
                            Event::Finished {
                                direction: Direction::Incoming,
                                ok: true,
                                target,
                                files,
                                ..
                            } => {
                                pending_notifs.push((
                                    format!("Received from {target}"),
                                    summarize_files(files),
                                ));
                            }
                            Event::TextOffer {
                                from_name,
                                preview,
                                is_paired,
                                verification_code,
                                ..
                            } => {
                                let title = if *is_paired {
                                    format!("Text from {from_name}")
                                } else {
                                    let code = verification_code.as_deref().unwrap_or("----");
                                    format!("Nearby text from {from_name} (Code {code})")
                                };
                                pending_notifs.push((title, preview.clone()));
                            }
                            Event::TextReceived {
                                from_device_id,
                                from_name,
                                text,
                                ..
                            } => {
                                let auto_copy = this
                                    .state
                                    .trusted
                                    .iter()
                                    .any(|t| t.device_id == *from_device_id && t.auto_copy_text);
                                if auto_copy && !clipboard_guard::looks_like_secret_text(text) {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                    this.show_toast(
                                        format!("Copied text from {from_name}"),
                                        ToastKind::Success,
                                        cx,
                                    );
                                }
                                let preview: String = text.chars().take(120).collect();
                                pending_notifs.push((
                                    format!("Text received from {from_name}"),
                                    preview,
                                ));
                            }
                            Event::Paired(info) => {
                                if this.qr_open && this.qr_tab == 1 {
                                    this.qr_open = false;
                                    this.pair_uri_draft.clear();
                                    this.pair_uri_error = None;
                                }
                                let _ = info;
                            }
                            Event::WebDropActivity {
                                direction,
                                name,
                                peer_ip,
                                ..
                            } => {
                                let title = match direction {
                                    Direction::Incoming => format!("Web upload from {peer_ip}"),
                                    Direction::Outgoing => format!("Web download by {peer_ip}"),
                                };
                                pending_notifs.push((title, name.clone()));
                            }
                            _ => {}
                        }
                        this.state.apply_event(ev, now);
                    }
                    this.populate_offer_preflight();
                    this.state.tick(now);
                    this.sync_tray();

                    if this.state.history_dirty {
                        this.state.history_dirty = false;
                        history::save_history(&this.config_dir, &this.state.history);
                    }

                    if !pending_notifs.is_empty() && this.prefs.desktop_notifications {
                        let win_active = this
                            .active_window
                            .and_then(|w| {
                                w.update(cx, |_, window, _| window.is_window_active()).ok()
                            })
                            .unwrap_or(false);
                        if !win_active {
                            for (title, body) in pending_notifs {
                                notifications::notify_async(title, body);
                            }
                        }
                    }

                    let had_text_offer = this.state.text_offer.is_some();
                    let cur_toast_exp = this.state.toast.as_ref().map(|(_, exp)| *exp);
                    if cur_toast_exp.is_some() && (cur_toast_exp != had_toast_exp || saw_refresh) {
                        this.schedule_toast_expiry(cx);
                    }
                    if this.state.offer.is_some() && !had_offer {
                        this.offer_auto_accept = false;
                        this.ensure_offer_ticker(cx);
                    }
                    if this.state.text_offer.is_some() && !had_text_offer {
                        this.text_offer_auto_accept = false;
                    }
                    if this.state.transfers.iter().any(|t| t.finished.is_none()) {
                        this.ensure_transfer_ticker(cx);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Throttled background update check (silent on error for offline/LAN-only setups).
        if prefs.auto_check_updates && !has_demo_queue {
            let elapsed = now_unix_secs().saturating_sub(prefs.last_update_check_secs);
            if elapsed >= AUTO_CHECK_INTERVAL_SECS {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            check_for_update(UpdateKind::Desktop, env!("CARGO_PKG_VERSION"))
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        match res {
                            Ok(UpdateCheck::Available(info)) => {
                                this.prefs.last_update_check_secs = now_unix_secs();
                                this.prefs.save(&this.config_dir);
                                this.update_state = UpdateUiState::Available(info);
                                cx.notify();
                            }
                            Ok(UpdateCheck::UpToDate { .. }) => {
                                this.prefs.last_update_check_secs = now_unix_secs();
                                this.prefs.save(&this.config_dir);
                            }
                            Err(_) => {}
                        }
                    });
                })
                .detach();
            }
        }

        // Reactive system tray menu & click loop (0% idle CPU).
        if let Some(mut tray_rx) = tray_rx {
            cx.spawn(async move |this, cx| {
                while let Some(action) = tray_rx.recv().await {
                    let res = this.update(cx, |this, cx| match action {
                        TrayAction::Open => {
                            this.present_window(cx);
                        }
                        TrayAction::OpenDownloads => {
                            open_folder(&this.downloads);
                        }
                        TrayAction::SetReceiveMode(mode) => {
                            this.set_receive_mode_explicit(mode, cx);
                        }
                        TrayAction::ToggleDnd => {
                            this.toggle_dnd(cx);
                        }
                        TrayAction::SendClipboardTo(dev_id) => {
                            this.send_clipboard_from_tray(dev_id, cx);
                        }
                        TrayAction::ToggleWebDrop => {
                            this.toggle_web_drop_from_tray(cx);
                        }
                        TrayAction::CancelTransfer(tid) => {
                            if let Some(h) = &this.handle {
                                h.cancel_transfer(tid);
                            }
                            this.sync_tray();
                            cx.notify();
                        }
                        TrayAction::Quit => {
                            this.force_quit.store(true, Ordering::Release);
                            let _ = this.tray.take();
                            cx.quit();
                        }
                    });
                    if res.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }

        // Reactive single-instance IPC command loop (0% idle CPU).
        if let Some(mut ipc_rx) = ipc_rx {
            cx.spawn(async move |this, cx| {
                while let Some(cmd) = ipc_rx.recv().await {
                    let res = this.update(cx, |this, cx| {
                        this.present_window(cx);
                        if let IpcCommand::SendPaths(paths) = cmd {
                            if !paths.is_empty() {
                                this.queue_paths_async(paths, cx);
                            }
                        }
                        cx.notify();
                    });
                    if res.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }

        // Queue any initial --send paths after construction completes.
        if !initial_send_paths.is_empty() {
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.queue_paths_async(initial_send_paths, cx);
                });
            })
            .detach();
        }

        let autostart_enabled = os_integration::is_autostart_enabled();
        let context_menu_enabled = os_integration::is_context_menu_enabled();

        let default_device_name = device_name.clone();
        Self {
            state,
            handle: None,
            handle_slot,
            device_name,
            default_device_name,
            config_dir,
            downloads,
            default_downloads,
            print_pairing_uri,
            printed_uri: false,
            startup_error: None,
            qr_image: None,
            qr_uri_cached: String::new(),
            brand_image,
            prefs,
            update_state: UpdateUiState::Idle,
            update_modal_open: false,
            settings_open: false,
            settings_tab: SettingsTab::General,
            settings_net_interfaces: Vec::new(),
            settings_downloads_free_bytes: None,
            legal_open: false,
            legal_tab: 0,
            autostart_enabled,
            context_menu_enabled,
            tray,
            ipc_server,
            instance_mutex,
            active_window: None,
            reopening_window: false,
            force_quit,
            qr_open: false,
            qr_tab: 0,
            pair_uri_draft: String::new(),
            pair_uri_error: None,
            queue_thumbs: std::collections::HashMap::new(),
            web_drop_open: false,
            web_drop_qr_image: None,
            web_drop_url_cached: String::new(),
            web_drop_allow_upload: true,
            web_drop_allow_preview: false,
            web_drop_one_time: false,
            web_drop_pin_enabled: false,
            web_drop_pin_code: String::new(),
            web_drop_idle_secs: 15 * 60,
            web_drop_note_draft: String::new(),
            rename_open: false,
            rename_draft: String::new(),
            rename_error: None,
            manual_ip_target_id: None,
            manual_ip_target_name: String::new(),
            manual_ip_draft: String::new(),
            manual_ip_error: None,
            text_send_open: false,
            text_draft: String::new(),
            text_target_id: None,
            text_offer_auto_accept: false,
            telemetry_open: false,
            forget_confirm_id: None,
            offer_auto_accept: false,
            offer_ticker_running: false,
            transfer_ticker_running: false,
            toast_gen: 0,
            focus_handle,
            _appearance_sub: None,
        }
    }

    fn palette(&self, window: &Window) -> Palette {
        Palette::for_mode(self.prefs.theme, window.appearance())
    }

    fn cycle_theme(&mut self, cx: &mut Context<Self>) {
        self.set_theme_explicit(self.prefs.theme.next(), cx);
    }

    fn set_theme_explicit(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.prefs.theme = mode;
        self.prefs.save(&self.config_dir);
        cx.set_window_appearance(mode.window_appearance_override());
        cx.notify();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.autostart_enabled = os_integration::is_autostart_enabled();
        self.context_menu_enabled = os_integration::is_context_menu_enabled();
        self.settings_net_interfaces = list_network_interfaces();
        self.settings_downloads_free_bytes = available_disk_space(&self.downloads);
        self.settings_open = true;
        cx.notify();
    }

    fn refresh_settings_interfaces(&mut self, cx: &mut Context<Self>) {
        self.settings_net_interfaces = list_network_interfaces();
        self.show_toast("Network interfaces refreshed", ToastKind::Info, cx);
        cx.notify();
    }

    fn cycle_receive_mode(&mut self, cx: &mut Context<Self>) {
        let next = self.state.receive_mode.next();
        self.set_receive_mode_explicit(next, cx);
    }

    fn set_receive_mode_explicit(&mut self, mode: ReceiveMode, cx: &mut Context<Self>) {
        self.state.receive_mode = mode;
        self.prefs.receive_mode = mode.persisted();
        self.prefs.save(&self.config_dir);
        if let Some(h) = &self.handle {
            h.set_receive_mode(mode);
        }
        self.sync_tray();
        let msg = match mode {
            ReceiveMode::Everyone => "Visibility: Everyone (asks before accepting)",
            ReceiveMode::EveryoneTenMin => "Visibility: Everyone for 10 min (then Paired only)",
            ReceiveMode::PairedOnly => "Visibility: Paired only",
        };
        self.show_toast(msg, ToastKind::Info, cx);
    }

    fn toggle_dnd(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.dnd;
        self.state.dnd = next;
        if let Some(h) = &self.handle {
            h.set_dnd(next);
        }
        self.sync_tray();
        let msg = if next {
            "Do Not Disturb enabled (incoming offers muted)"
        } else {
            "Do Not Disturb disabled"
        };
        self.show_toast(msg, ToastKind::Info, cx);
    }

    fn sync_tray(&mut self) {
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        let now = Instant::now();
        let active = self.state.transfers.iter().find(|t| t.finished.is_none());
        let (active_summary, active_transfer_id) = match active {
            Some(t) => {
                let verb = if t.direction == Direction::Incoming {
                    "Receiving"
                } else {
                    "Sending"
                };
                let pct = t.percent();
                let spd = t.speed_mbps(now);
                (
                    Some(format!("{verb} {pct:.0}% · {spd:.1} MB/s")),
                    Some(t.id),
                )
            }
            None => (None, None),
        };
        let online_devices = self
            .state
            .trusted
            .iter()
            .filter(|d| self.state.is_online(&d.device_id))
            .map(|d| TrayDeviceItem {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
            })
            .collect();
        tray.sync(&TrayState {
            receive_mode: self.state.receive_mode,
            dnd: self.state.dnd,
            web_drop_active: self.state.web_drop.is_some(),
            online_devices,
            active_summary,
            active_transfer_id,
        });
    }

    fn send_clipboard_from_tray(&mut self, target_id: String, cx: &mut Context<Self>) {
        let Some(h) = self.handle.clone() else {
            notifications::notify_async("aerodrop", "Service is still starting");
            return;
        };
        if clipboard_guard::is_clipboard_sensitive() {
            let msg = "Clipboard marked sensitive; skipped sending";
            self.show_toast(msg, ToastKind::Warning, cx);
            notifications::notify_async("aerodrop", msg);
            return;
        }
        let Some(item) = cx.read_from_clipboard() else {
            notifications::notify_async("aerodrop", "Clipboard is empty");
            return;
        };
        let mut paths = Vec::new();
        let mut clip_img: Option<Image> = None;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::ExternalPaths(ext) => paths.extend(ext.0.iter().cloned()),
                ClipboardEntry::Image(im) if clip_img.is_none() => clip_img = Some(im.clone()),
                _ => {}
            }
        }
        let target_label = self.state.display_target(&target_id);
        if !paths.is_empty() {
            self.state.record_outbound_paths(&target_id, paths.clone());
            h.send_files(target_id, paths);
            notifications::notify_async("aerodrop", format!("Sending clipboard files to {target_label}"));
        } else if let Some(im) = clip_img {
            let name = clipboard_image_filename(im.format);
            let size = im.bytes.len() as u64;
            h.send_items(
                target_id,
                vec![SendItem {
                    rel_path: name,
                    size,
                    source: Arc::new(BytesSource::new(im.bytes)),
                }],
            );
            notifications::notify_async("aerodrop", format!("Sending screenshot to {target_label}"));
        } else if let Some(text) = item.text().filter(|t| !t.trim().is_empty()) {
            h.send_text(target_id, text);
            notifications::notify_async("aerodrop", format!("Sending clipboard text to {target_label}"));
        } else {
            notifications::notify_async("aerodrop", "Clipboard has nothing sendable");
        }
        cx.notify();
    }

    fn toggle_web_drop_from_tray(&mut self, cx: &mut Context<Self>) {
        if self.state.web_drop.is_some() {
            if let Some(h) = &self.handle {
                h.stop_web_drop();
            }
            self.state.web_drop = None;
            self.sync_tray();
            cx.notify();
            return;
        }
        self.start_or_restart_web_drop(cx);
        if let Some(info) = &self.state.web_drop {
            cx.write_to_clipboard(ClipboardItem::new_string(info.url.clone()));
            let body = if let Some(pin) = &info.pin {
                format!("Link copied (PIN: {pin})")
            } else {
                "Guest Web Drop link copied to clipboard".to_string()
            };
            self.show_toast(body.clone(), ToastKind::Success, cx);
            notifications::notify_async("Guest Web Drop started", body);
        }
    }

    fn populate_offer_preflight(&mut self) {
        let Some(offer) = self.state.offer.as_mut() else {
            return;
        };
        if !offer.dest_dir.as_os_str().is_empty() {
            return;
        }
        let peer_dir = self
            .state
            .trusted
            .iter()
            .find(|t| t.device_id == offer.from_device_id)
            .and_then(|t| t.receive_dir.clone());
        let dest = peer_dir.unwrap_or_else(|| self.downloads.clone());
        offer.free_bytes = available_disk_space(&dest);
        offer.dest_dir = dest;
    }

    fn send_queued_items_to(&mut self, target_id: String, cx: &mut Context<Self>) {
        let Some(h) = self.handle.clone() else {
            self.show_toast("Starting…", ToastKind::Warning, cx);
            return;
        };
        let items = self.state.take_queue_items();
        if items.is_empty() {
            return;
        }
        let has_mem = items
            .iter()
            .any(|q| matches!(q.source, QueuedSource::Bytes(_)));
        for q in &items {
            self.queue_thumbs.remove(&q.id);
        }
        if !has_mem {
            let paths: Vec<PathBuf> = items
                .into_iter()
                .filter_map(|q| match q.source {
                    QueuedSource::Path(p) => Some(p),
                    QueuedSource::Bytes(_) => None,
                })
                .collect();
            self.state.record_outbound_paths(&target_id, paths.clone());
            h.send_files(target_id, paths);
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move {
                    let mut send_items = Vec::new();
                    for q in items {
                        match q.source {
                            QueuedSource::Path(p) => {
                                let expanded =
                                    aerodrop_core::ServiceHandle::collect_send_items(&[p])?;
                                send_items.extend(expanded);
                            }
                            QueuedSource::Bytes(data) => {
                                let size = data.len() as u64;
                                send_items.push(SendItem {
                                    rel_path: q.name,
                                    size,
                                    source: Arc::new(BytesSource::from_arc(data)),
                                });
                            }
                        }
                    }
                    Ok::<Vec<SendItem>, anyhow::Error>(send_items)
                })
                .await;
            let _ = this.update(cx, |this, cx| match built {
                Ok(si) => {
                    h.send_items(target_id, si);
                    cx.notify();
                }
                Err(e) => {
                    this.show_toast(format!("Send failed: {e:#}"), ToastKind::Error, cx);
                }
            });
        })
        .detach();
    }

    fn accept_offer_to_folder(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = self.state.offer.clone() else {
            return;
        };
        let opt_in = self.offer_auto_accept;
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new().pick_folder().await;
            let Some(folder) = picked else { return };
            let dest = folder.path().to_path_buf();
            let _ = this.update(cx, |this, cx| {
                if let Some(h) = &this.handle {
                    if offer.is_paired && opt_in {
                        let _ = h.set_auto_accept(&offer.from_device_id, true);
                    }
                    h.respond_offer_with_options(
                        offer.transfer_id,
                        true,
                        !offer.is_paired && opt_in,
                        Some(dest),
                    );
                    this.state.clear_offer();
                    this.offer_auto_accept = false;
                    this.populate_offer_preflight();
                    if this.state.offer.is_some() {
                        this.ensure_offer_ticker(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_peer_receive_dir_async(&mut self, device_id: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new().pick_folder().await;
            let Some(folder) = picked else { return };
            let path = folder.path().to_path_buf();
            let _ = this.update(cx, |this, cx| {
                if let Some(h) = &this.handle {
                    match h.set_peer_receive_dir(&device_id, Some(path.clone())) {
                        Ok(()) => {
                            this.show_toast(
                                format!("Receive folder set to {}", path.display()),
                                ToastKind::Success,
                                cx,
                            );
                        }
                        Err(e) => {
                            this.show_toast(format!("{e:#}"), ToastKind::Error, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn submit_pair_uri(&mut self, cx: &mut Context<Self>) {
        let raw = self.pair_uri_draft.trim().to_string();
        if raw.is_empty() {
            self.pair_uri_error = Some("Paste an aerodrop:// pairing URI first".into());
            cx.notify();
            return;
        }
        let Some(h) = &self.handle else {
            self.pair_uri_error = Some("Service is still starting".into());
            cx.notify();
            return;
        };
        match h.pair_with_uri(&raw) {
            Ok(()) => {
                self.pair_uri_error = None;
                self.show_toast("Pairing requested…", ToastKind::Info, cx);
            }
            Err(e) => {
                self.pair_uri_error = Some(format!("{e:#}"));
            }
        }
        cx.notify();
    }

    fn push_web_drop_note(&mut self, cx: &mut Context<Self>) {
        let draft = self.web_drop_note_draft.clone();
        if draft.trim().is_empty() {
            return;
        }
        let Some(h) = &self.handle else {
            return;
        };
        match h.web_drop_push_text(draft) {
            Ok(()) => {
                self.web_drop_note_draft.clear();
                self.show_toast("Sent note to Web Drop guests", ToastKind::Success, cx);
            }
            Err(e) => {
                self.show_toast(format!("{e:#}"), ToastKind::Error, cx);
            }
        }
        cx.notify();
    }

    fn send_paths_to(&mut self, target_id: String, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        match &self.handle {
            Some(h) => {
                self.state.record_outbound_paths(&target_id, paths.clone());
                h.send_files(target_id, paths);
                cx.notify();
            }
            None => self.show_toast("Service still starting…", ToastKind::Warning, cx),
        }
    }

    fn has_active_transfer(&self) -> bool {
        self.state.transfers.iter().any(|t| t.finished.is_none())
    }

    fn toggle_auto_check_updates(&mut self, cx: &mut Context<Self>) {
        self.prefs.auto_check_updates = !self.prefs.auto_check_updates;
        self.prefs.save(&self.config_dir);
        cx.notify();
    }

    fn check_for_updates_manual(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_state,
            UpdateUiState::Checking | UpdateUiState::Downloading { .. } | UpdateUiState::Installing { .. }
        ) {
            return;
        }
        self.update_state = UpdateUiState::Checking;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    check_for_update(UpdateKind::Desktop, env!("CARGO_PKG_VERSION"))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(UpdateCheck::Available(info)) => {
                        this.prefs.last_update_check_secs = now_unix_secs();
                        this.prefs.save(&this.config_dir);
                        this.update_state = UpdateUiState::Available(info);
                    }
                    Ok(UpdateCheck::UpToDate { latest, .. }) => {
                        this.prefs.last_update_check_secs = now_unix_secs();
                        this.prefs.save(&this.config_dir);
                        this.update_state = UpdateUiState::UpToDate {
                            latest: latest.to_string(),
                        };
                    }
                    Err(e) => {
                        this.update_state = UpdateUiState::Error {
                            message: e.to_string(),
                            release_url: RELEASES_PAGE_URL.to_string(),
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install_update(&mut self, info: UpdateInfo, cx: &mut Context<Self>) {
        if self.has_active_transfer() {
            self.show_toast(
                "Wait for active transfers to finish before updating",
                ToastKind::Warning,
                cx,
            );
            return;
        }
        if matches!(
            self.update_state,
            UpdateUiState::Downloading { .. } | UpdateUiState::Installing { .. }
        ) {
            return;
        }

        let initial_total = info.asset_size;
        self.update_state = UpdateUiState::Downloading {
            info: info.clone(),
            downloaded: 0,
            total: initial_total,
        };
        cx.notify();

        let downloaded_ctr = Arc::new(AtomicU64::new(0));
        let total_ctr = Arc::new(AtomicU64::new(initial_total));
        let done_flag = Arc::new(AtomicBool::new(false));

        // Mirror atomic download progress into the modal every 150 ms.
        {
            let downloaded_tick = downloaded_ctr.clone();
            let total_tick = total_ctr.clone();
            let done_tick = done_flag.clone();
            cx.spawn(async move |this, cx| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                if done_tick.load(Ordering::Acquire) {
                    break;
                }
                let d = downloaded_tick.load(Ordering::Relaxed);
                let t = total_tick.load(Ordering::Relaxed);
                let keep = this
                    .update(cx, |this, cx| {
                        if let UpdateUiState::Downloading {
                            downloaded, total, ..
                        } = &mut this.update_state
                        {
                            *downloaded = d;
                            *total = t;
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            })
            .detach();
        }

        let info_for_dl = info.clone();
        let downloaded_bg = downloaded_ctr.clone();
        let total_bg = total_ctr.clone();
        let done_bg = done_flag.clone();
        cx.spawn(async move |this, cx| {
            let dl_res = cx
                .background_executor()
                .spawn(async move {
                    let res = download_and_verify_update(&info_for_dl, |d, t| {
                        downloaded_bg.store(d, Ordering::Relaxed);
                        if t > 0 {
                            total_bg.store(t, Ordering::Relaxed);
                        }
                    });
                    done_bg.store(true, Ordering::Release);
                    res
                })
                .await;

            let staged = match dl_res {
                Ok(s) => s,
                Err(e) => {
                    let release_url = match &e {
                        UpdateError::NotWritable { release_url, .. } => release_url.clone(),
                        _ => info.release_url.clone(),
                    };
                    let _ = this.update(cx, |this, cx| {
                        this.update_state = UpdateUiState::Error {
                            message: e.to_string(),
                            release_url,
                        };
                        cx.notify();
                    });
                    return;
                }
            };

            // Abort before touching disk if a transfer started during the download.
            let busy = this
                .update(cx, |this, cx| {
                    if this.has_active_transfer() {
                        this.update_state = UpdateUiState::Available(info.clone());
                        this.show_toast(
                            "Wait for active transfers to finish before updating",
                            ToastKind::Warning,
                            cx,
                        );
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(true);
            if busy {
                let _ = std::fs::remove_file(&staged.staged_path);
                return;
            }

            // Swap the executable BEFORE shutting down the service so a failed swap
            // leaves the running application and LAN service intact.
            let swap_res = cx
                .background_executor()
                .spawn(async move { apply_staged_binary(&staged) })
                .await;

            let installed = match swap_res {
                Ok(ok) => ok,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.update_state = UpdateUiState::Error {
                            message: format!("Failed to replace executable: {e}"),
                            release_url: info.release_url.clone(),
                        };
                        cx.notify();
                    });
                    return;
                }
            };

            let (handle_to_stop, ipc_to_stop, mutex_to_drop) = this
                .update(cx, |this, cx| {
                    this.update_state = UpdateUiState::Installing {
                        version: installed.version.to_string(),
                    };
                    this.force_quit.store(true, Ordering::Release);
                    let _ = this.tray.take();
                    cx.notify();
                    let h = this.handle.take();
                    if let Ok(mut slot) = this.handle_slot.lock() {
                        *slot = None;
                    }
                    let ipc = this.ipc_server.lock().ok().and_then(|mut g| g.take());
                    let mtx = this.instance_mutex.lock().ok().and_then(|mut g| g.take());
                    (h, ipc, mtx)
                })
                .ok()
                .unwrap_or((None, None, None));

            let exe_path = installed.exe_path.clone();
            let installed_ver = installed.version.to_string();
            let relaunch_res = cx
                .background_executor()
                .spawn(async move {
                    os_integration::sync_installed_display_version(&installed_ver);
                    if let Some(srv) = ipc_to_stop {
                        srv.stop();
                    }
                    drop(mutex_to_drop);
                    if let Some(h) = handle_to_stop {
                        h.shutdown_and_wait(Duration::from_secs(2));
                    }
                    spawn_relaunch(&exe_path)
                })
                .await;

            let _ = this.update(cx, |this, cx| match relaunch_res {
                Ok(()) => cx.quit(),
                Err(e) => {
                    this.update_state = UpdateUiState::Error {
                        message: format!(
                            "Updated to v{}, but could not relaunch automatically ({e}). Please restart aerodrop.",
                            installed.version
                        ),
                        release_url: info.release_url.clone(),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn refresh_devices(&mut self, cx: &mut Context<Self>) {
        if self.state.refreshing_peers {
            return;
        }
        match &self.handle {
            Some(h) => {
                self.state.begin_refresh_peers();
                h.refresh_peers();
                cx.notify();
            }
            None => self.show_toast("Service still starting…", ToastKind::Warning, cx),
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>, kind: ToastKind, cx: &mut Context<Self>) {
        self.state.toast_with_kind(msg.into(), kind, Instant::now());
        self.schedule_toast_expiry(cx);
        cx.notify();
    }

    fn schedule_toast_expiry(&mut self, cx: &mut Context<Self>) {
        self.toast_gen += 1;
        let gen = self.toast_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_gen == gen {
                    this.state.toast = None;
                    this.state.toast_kind = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Runs a 1 s ticker ONLY while at least one transfer is active so stalled
    /// throughput figures decay cleanly to 0 MB/s.
    fn ensure_transfer_ticker(&mut self, cx: &mut Context<Self>) {
        if self.transfer_ticker_running {
            return;
        }
        self.transfer_ticker_running = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let keep = this
                .update(cx, |this, cx| {
                    let has_active = this.state.transfers.iter().any(|t| t.finished.is_none());
                    if !has_active {
                        this.transfer_ticker_running = false;
                        this.sync_tray();
                        return false;
                    }
                    this.sync_tray();
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep {
                break;
            }
        })
        .detach();
    }

    /// Runs a 1 s countdown ticker ONLY while an incoming offer modal is visible.
    fn ensure_offer_ticker(&mut self, cx: &mut Context<Self>) {
        if self.offer_ticker_running {
            return;
        }
        self.offer_ticker_running = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let keep = this
                .update(cx, |this, cx| {
                    let now = Instant::now();
                    this.state.tick(now);
                    let Some(offer) = &this.state.offer else {
                        this.offer_ticker_running = false;
                        return false;
                    };
                    if offer.remaining_secs(now) == 0 {
                        this.state.clear_offer();
                        this.offer_auto_accept = false;
                        cx.notify();
                        if this.state.offer.is_none() {
                            this.offer_ticker_running = false;
                            return false;
                        }
                        return true;
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep {
                break;
            }
        })
        .detach();
    }

    fn queue_paths_async(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let pending_dirs = self.state.add_paths_fast(paths);
        if !pending_dirs.is_empty() {
            cx.spawn(async move |this, cx| {
                let measured = cx
                    .background_executor()
                    .spawn(async move {
                        pending_dirs
                            .into_iter()
                            .map(|(id, p)| (id, crate::state::dir_size(&p)))
                            .collect::<Vec<_>>()
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    for (id, sz) in measured {
                        this.state.set_item_size(id, sz);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn pick_files_async(&mut self, send_to: Option<String>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new().pick_files().await;
            let Some(handles) = picked else { return };
            let paths: Vec<PathBuf> = handles.into_iter().map(|h| h.path().to_path_buf()).collect();
            if paths.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(target_id) = send_to {
                    match &this.handle {
                        Some(h) => {
                            this.state.record_outbound_paths(&target_id, paths.clone());
                            h.send_files(target_id, paths);
                        }
                        None => this.show_toast("Service still starting…", ToastKind::Warning, cx),
                    }
                } else {
                    this.queue_paths_async(paths, cx);
                }
            });
        })
        .detach();
    }

    fn pick_folder_async(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new().pick_folder().await;
            let Some(folder) = picked else { return };
            let path = folder.path().to_path_buf();
            let _ = this.update(cx, |this, cx| {
                this.queue_paths_async(vec![path], cx);
            });
        })
        .detach();
    }

    fn respond_offer(&mut self, accept: bool, cx: &mut Context<Self>) {
        let Some(offer) = self.state.offer.clone() else {
            return;
        };
        let opt_in = self.offer_auto_accept;
        match &self.handle {
            Some(h) => {
                if offer.is_paired {
                    if accept && opt_in {
                        let _ = h.set_auto_accept(&offer.from_device_id, true);
                    }
                    h.respond_offer(offer.transfer_id, accept);
                } else {
                    h.respond_offer_with_trust(offer.transfer_id, accept, accept && opt_in);
                }
                self.state.clear_offer();
                self.offer_auto_accept = false;
                self.populate_offer_preflight();
                if self.state.offer.is_some() {
                    self.ensure_offer_ticker(cx);
                }
            }
            None => self.show_toast("Service still starting…", ToastKind::Warning, cx),
        }
        cx.notify();
    }

    fn ensure_qr_image(&mut self) {
        let Some(qr) = &self.state.qr else { return };
        if qr.uri == self.qr_uri_cached && self.qr_image.is_some() {
            return;
        }
        let Ok(code) = qrcode::QrCode::with_error_correction_level(
            qr.uri.as_bytes(),
            qrcode::EcLevel::H,
        ) else {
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

    fn ensure_web_drop_qr_image(&mut self) {
        let Some(wd) = &self.state.web_drop else {
            return;
        };
        if wd.url == self.web_drop_url_cached && self.web_drop_qr_image.is_some() {
            return;
        }
        let Ok(code) = qrcode::QrCode::with_error_correction_level(
            wd.url.as_bytes(),
            qrcode::EcLevel::H,
        ) else {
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
            self.web_drop_qr_image = Some(Arc::new(Image::from_bytes(ImageFormat::Png, bytes)));
            self.web_drop_url_cached = wd.url.clone();
        }
    }

    fn start_or_restart_web_drop(&mut self, cx: &mut Context<Self>) {
        let Some(h) = &self.handle else {
            self.show_toast("Service still starting…", ToastKind::Warning, cx);
            return;
        };
        let mut files: Vec<WebDropFile> = Vec::new();
        for q in &self.state.queue {
            match &q.source {
                QueuedSource::Path(p) => {
                    let mut expanded =
                        aerodrop_core::collect_web_drop_files(std::slice::from_ref(p));
                    for mut wf in expanded.drain(..) {
                        wf.id = files.len();
                        files.push(wf);
                    }
                }
                QueuedSource::Bytes(data) => {
                    files.push(WebDropFile {
                        id: files.len(),
                        name: q.name.clone(),
                        size: data.len() as u64,
                        source: WebDropSource::Stream(Arc::new(BytesSource::from_arc(data.clone()))),
                    });
                }
            }
        }
        let pin = if self.web_drop_pin_enabled {
            if self.web_drop_pin_code.len() != 4 {
                self.web_drop_pin_code = generate_random_pin();
            }
            Some(self.web_drop_pin_code.clone())
        } else {
            None
        };
        let options = WebDropOptions {
            allow_upload: self.web_drop_allow_upload,
            allow_preview: self.web_drop_allow_preview,
            one_time: self.web_drop_one_time,
            pin,
            idle_timeout: if self.web_drop_idle_secs == 0 {
                None
            } else {
                Some(Duration::from_secs(self.web_drop_idle_secs))
            },
        };
        match h.start_web_drop_files_with_options(files, options) {
            Ok(info) => {
                self.state.web_drop = Some(info);
                self.ensure_web_drop_qr_image();
                self.sync_tray();
                cx.notify();
            }
            Err(e) => {
                self.show_toast(format!("Web Drop failed: {e:#}"), ToastKind::Error, cx);
            }
        }
    }

    fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let draft = self.rename_draft.trim().to_string();
        if draft.is_empty() {
            self.rename_error = Some("Name cannot be empty".to_string());
            cx.notify();
            return;
        }
        match &self.handle {
            Some(h) => match h.set_device_name(draft) {
                Ok(saved) => {
                    self.device_name = saved.clone();
                    self.rename_open = false;
                    self.rename_error = None;
                    self.show_toast(format!("Renamed to {saved}"), ToastKind::Success, cx);
                }
                Err(e) => {
                    self.rename_error = Some(e.to_string());
                    cx.notify();
                }
            },
            None => {
                self.rename_error = Some("Service is still starting…".to_string());
                cx.notify();
            }
        }
    }

    fn respond_text_offer(&mut self, accept: bool, cx: &mut Context<Self>) {
        let Some(offer) = self.state.text_offer.clone() else {
            return;
        };
        let opt_in = self.text_offer_auto_accept;
        match &self.handle {
            Some(h) => {
                if offer.is_paired {
                    if accept && opt_in {
                        let _ = h.set_auto_accept(&offer.from_device_id, true);
                    }
                    h.respond_offer(offer.transfer_id, accept);
                } else {
                    h.respond_offer_with_trust(offer.transfer_id, accept, accept && opt_in);
                }
                self.state.clear_text_offer();
                self.text_offer_auto_accept = false;
            }
            None => self.show_toast("Service still starting…", ToastKind::Warning, cx),
        }
        cx.notify();
    }

    fn default_text_target_id(&self) -> Option<String> {
        self.state
            .trusted
            .iter()
            .find(|d| self.state.is_online(&d.device_id))
            .or_else(|| self.state.trusted.first())
            .map(|d| d.device_id.clone())
            .or_else(|| self.state.peers.first().map(|p| p.device_id.clone()))
    }

    fn open_text_composer(&mut self, prefill: String, cx: &mut Context<Self>) {
        self.open_text_composer_for(None, prefill, cx);
    }

    fn open_text_composer_for(
        &mut self,
        target_id: Option<String>,
        prefill: String,
        cx: &mut Context<Self>,
    ) {
        self.text_draft = prefill;
        if let Some(id) = target_id {
            self.text_target_id = Some(id);
        } else if self.text_target_id.as_deref().is_none_or(|id| {
            !self.state.trusted.iter().any(|d| d.device_id == id)
                && !self.state.peers.iter().any(|p| p.device_id == id)
        }) {
            self.text_target_id = self.default_text_target_id();
        }
        self.text_send_open = true;
        cx.notify();
    }

    fn submit_text_drop(&mut self, cx: &mut Context<Self>) {
        let draft = self.text_draft.clone();
        if draft.trim().is_empty() {
            self.show_toast("Enter text or a link first", ToastKind::Warning, cx);
            return;
        }
        if draft.len() > MAX_TEXT_DROP_BYTES {
            self.show_toast("Text exceeds 256 KiB limit", ToastKind::Error, cx);
            return;
        }
        let Some(target) = self
            .text_target_id
            .clone()
            .or_else(|| self.default_text_target_id())
        else {
            self.show_toast("No devices found on Wi-Fi yet", ToastKind::Warning, cx);
            return;
        };
        match &self.handle {
            Some(h) => {
                h.send_text(target, draft);
                self.text_draft.clear();
                self.text_send_open = false;
            }
            None => self.show_toast("Service still starting…", ToastKind::Warning, cx),
        }
        cx.notify();
    }

    fn pick_downloads_dir_async(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new().pick_folder().await;
            let Some(folder) = picked else { return };
            let path = folder.path().to_path_buf();
            let _ = this.update(cx, |this, cx| {
                this.downloads = path.clone();
                this.prefs.downloads_dir = Some(path.clone());
                this.prefs.save(&this.config_dir);
                this.settings_downloads_free_bytes = available_disk_space(&path);
                if let Some(h) = &this.handle {
                    h.set_downloads_dir(path.clone());
                }
                this.show_toast(
                    format!("Receive folder set to {}", path.display()),
                    ToastKind::Success,
                    cx,
                );
            });
        })
        .detach();
    }

    fn set_organize_mode_explicit(&mut self, mode: OrganizeMode, cx: &mut Context<Self>) {
        self.prefs.organize_mode = mode;
        self.prefs.save(&self.config_dir);
        if let Some(h) = &self.handle {
            h.set_organize_mode(mode);
        }
        cx.notify();
    }

    fn advertise_ip_label(&self) -> String {
        let Some(selected) = self.prefs.advertise_ip.as_deref() else {
            return "Auto (LAN)".to_string();
        };
        let found = self
            .settings_net_interfaces
            .iter()
            .find(|i| i.ip.to_string() == selected)
            .cloned()
            .or_else(|| {
                if self.settings_net_interfaces.is_empty() {
                    list_network_interfaces()
                        .into_iter()
                        .find(|i| i.ip.to_string() == selected)
                } else {
                    None
                }
            });
        if let Some(iface) = found {
            if iface.is_vpn {
                format!("{} (VPN · {})", iface.ip, iface.name)
            } else {
                format!("{} ({})", iface.ip, iface.name)
            }
        } else {
            selected.to_string()
        }
    }

    fn set_advertise_ip_explicit(&mut self, ip: Option<String>, cx: &mut Context<Self>) {
        let parsed = ip
            .as_deref()
            .and_then(|s| s.parse::<std::net::IpAddr>().ok());
        self.prefs.advertise_ip = ip;
        self.prefs.save(&self.config_dir);
        if let Some(h) = &self.handle {
            h.set_advertise_ip(parsed);
            self.state.qr = Some(h.pairing_qr());
        }
        let label = self.advertise_ip_label();
        self.show_toast(
            format!("QR / VPN interface set to {label}"),
            ToastKind::Info,
            cx,
        );
        cx.notify();
    }

    fn save_manual_ip(&mut self, cx: &mut Context<Self>) {
        let Some(target_id) = self.manual_ip_target_id.clone() else {
            return;
        };
        let raw = self.manual_ip_draft.trim().to_string();
        let parsed = if raw.is_empty() {
            None
        } else {
            match parse_manual_addr(&raw) {
                Ok(addr) => Some(addr),
                Err(e) => {
                    self.manual_ip_error = Some(format!("{e:#}"));
                    cx.notify();
                    return;
                }
            }
        };
        match &self.handle {
            Some(h) => match h.set_peer_manual_addr(&target_id, parsed) {
                Ok(()) => {
                    let msg = match parsed {
                        Some(a) => format!("Manual IP saved: {a}"),
                        None => "Manual IP cleared".to_string(),
                    };
                    self.manual_ip_target_id = None;
                    self.manual_ip_error = None;
                    self.show_toast(msg, ToastKind::Success, cx);
                }
                Err(e) => {
                    self.manual_ip_error = Some(format!("{e:#}"));
                }
            },
            None => {
                self.manual_ip_error = Some("Service is still starting".into());
            }
        }
        cx.notify();
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if self.qr_open && self.qr_tab == 1 {
            if ks.modifiers.control && (ks.key == "v" || ks.key == "V") {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(text) = item.text() {
                        for ch in text.chars() {
                            if !ch.is_control() && self.pair_uri_draft.len() < 1024 {
                                self.pair_uri_draft.push(ch);
                            }
                        }
                        self.pair_uri_error = None;
                        cx.notify();
                    }
                }
                return;
            }
            match ks.key.as_str() {
                "escape" => {
                    self.qr_open = false;
                    self.pair_uri_error = None;
                    cx.notify();
                }
                "enter" => {
                    self.submit_pair_uri(cx);
                }
                "backspace" => {
                    if ks.modifiers.control {
                        self.pair_uri_draft.clear();
                    } else {
                        self.pair_uri_draft.pop();
                    }
                    self.pair_uri_error = None;
                    cx.notify();
                }
                _ => {
                    if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                        if let Some(ch_str) = &ks.key_char {
                            if self.pair_uri_draft.len() + ch_str.len() <= 1024 {
                                self.pair_uri_draft.push_str(ch_str);
                                self.pair_uri_error = None;
                                cx.notify();
                            }
                        }
                    }
                }
            }
            return;
        }
        if self.web_drop_open && self.state.web_drop.is_some() {
            if ks.modifiers.control && (ks.key == "v" || ks.key == "V") {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(text) = item.text() {
                        if self.web_drop_note_draft.len() + text.len() <= MAX_TEXT_DROP_BYTES {
                            self.web_drop_note_draft.push_str(&text);
                        }
                        cx.notify();
                    }
                }
                return;
            }
            match ks.key.as_str() {
                "escape" => {
                    self.web_drop_open = false;
                    cx.notify();
                    return;
                }
                "enter" => {
                    self.push_web_drop_note(cx);
                    return;
                }
                "backspace" => {
                    if ks.modifiers.control {
                        self.web_drop_note_draft.clear();
                    } else {
                        self.web_drop_note_draft.pop();
                    }
                    cx.notify();
                    return;
                }
                _ => {
                    if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                        if let Some(ch_str) = &ks.key_char {
                            if self.web_drop_note_draft.len() + ch_str.len() <= MAX_TEXT_DROP_BYTES
                            {
                                self.web_drop_note_draft.push_str(ch_str);
                                cx.notify();
                            }
                            return;
                        }
                    }
                }
            }
        }
        if self.manual_ip_target_id.is_some() {
            if ks.modifiers.control && (ks.key == "v" || ks.key == "V") {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(text) = item.text() {
                        for ch in text.chars() {
                            if !ch.is_control() && self.manual_ip_draft.len() < 80 {
                                self.manual_ip_draft.push(ch);
                            }
                        }
                        self.manual_ip_error = None;
                        cx.notify();
                    }
                }
                return;
            }
            match ks.key.as_str() {
                "escape" => {
                    self.manual_ip_target_id = None;
                    self.manual_ip_error = None;
                    cx.notify();
                }
                "enter" => {
                    self.save_manual_ip(cx);
                }
                "backspace" => {
                    if ks.modifiers.control {
                        self.manual_ip_draft.clear();
                    } else {
                        self.manual_ip_draft.pop();
                    }
                    self.manual_ip_error = None;
                    cx.notify();
                }
                _ => {
                    if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                        if let Some(ch_str) = &ks.key_char {
                            if self.manual_ip_draft.len() + ch_str.len() <= 80 {
                                self.manual_ip_draft.push_str(ch_str);
                                self.manual_ip_error = None;
                                cx.notify();
                            }
                        }
                    }
                }
            }
            return;
        }
        if self.text_send_open {
            if ks.modifiers.control && (ks.key == "v" || ks.key == "V") {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(text) = item.text() {
                        if self.text_draft.len() + text.len() <= MAX_TEXT_DROP_BYTES {
                            self.text_draft.push_str(&text);
                        } else {
                            self.show_toast("Text exceeds 256 KiB limit", ToastKind::Warning, cx);
                        }
                        cx.notify();
                    }
                }
                return;
            }
            match ks.key.as_str() {
                "escape" => {
                    self.text_send_open = false;
                    cx.notify();
                }
                "enter" if ks.modifiers.control => {
                    self.submit_text_drop(cx);
                }
                "enter" if ks.modifiers.shift => {
                    if self.text_draft.len() < MAX_TEXT_DROP_BYTES {
                        self.text_draft.push('\n');
                        cx.notify();
                    }
                }
                "enter" => {
                    self.submit_text_drop(cx);
                }
                "backspace" => {
                    if ks.modifiers.control {
                        self.text_draft.clear();
                    } else {
                        self.text_draft.pop();
                    }
                    cx.notify();
                }
                _ => {
                    if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                        if let Some(ch_str) = &ks.key_char {
                            if self.text_draft.len() + ch_str.len() <= MAX_TEXT_DROP_BYTES {
                                self.text_draft.push_str(ch_str);
                                cx.notify();
                            }
                        }
                    }
                }
            }
            return;
        }
        if self.rename_open {
            if ks.modifiers.control && (ks.key == "v" || ks.key == "V") {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(text) = item.text() {
                        for ch in text.chars() {
                            if !ch.is_control() && self.rename_draft.chars().count() < 48 {
                                self.rename_draft.push(ch);
                            }
                        }
                        self.rename_error = None;
                        cx.notify();
                    }
                }
                return;
            }
            match ks.key.as_str() {
                "escape" => {
                    self.rename_open = false;
                    self.rename_error = None;
                    cx.notify();
                }
                "enter" => {
                    self.save_device_name(cx);
                }
                "backspace" => {
                    if ks.modifiers.control {
                        self.rename_draft.clear();
                    } else {
                        self.rename_draft.pop();
                    }
                    self.rename_error = None;
                    cx.notify();
                }
                _ => {
                    if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                        if let Some(ch_str) = &ks.key_char {
                            for ch in ch_str.chars() {
                                if !ch.is_control() && self.rename_draft.chars().count() < 48 {
                                    self.rename_draft.push(ch);
                                }
                            }
                            self.rename_error = None;
                            cx.notify();
                        }
                    }
                }
            }
            return;
        }
        if ks.modifiers.control || ks.modifiers.platform {
            match ks.key.as_str() {
                "," => {
                    if self.settings_open {
                        self.settings_open = false;
                        cx.notify();
                    } else {
                        self.open_settings(cx);
                    }
                    return;
                }
                "o" | "O" => {
                    self.pick_files_async(None, cx);
                    return;
                }
                "d" | "D" => {
                    self.pick_folder_async(cx);
                    return;
                }
                "r" | "R" => {
                    self.refresh_devices(cx);
                    return;
                }
                "v" | "V" => {
                    if let Some(item) = cx.read_from_clipboard() {
                        let mut paths = Vec::new();
                        let mut clip_img: Option<Image> = None;
                        for entry in item.entries() {
                            match entry {
                                ClipboardEntry::ExternalPaths(ext) => {
                                    paths.extend(ext.0.iter().cloned());
                                }
                                ClipboardEntry::Image(im) if clip_img.is_none() => {
                                    clip_img = Some(im.clone());
                                }
                                _ => {}
                            }
                        }
                        if !paths.is_empty() {
                            let count = paths.len();
                            self.queue_paths_async(paths, cx);
                            self.show_toast(
                                format!("Pasted {count} item(s) from clipboard"),
                                ToastKind::Info,
                                cx,
                            );
                        } else if let Some(im) = clip_img {
                            let name = clipboard_image_filename(im.format);
                            let sz = im.bytes.len() as u64;
                            let id = self.state.add_memory_item(
                                name,
                                im.bytes.clone(),
                                FileKind::Image,
                            );
                            self.queue_thumbs.insert(id, Arc::new(im));
                            self.show_toast(
                                format!("Pasted screenshot ({}) from clipboard", fmt_bytes(sz)),
                                ToastKind::Success,
                                cx,
                            );
                            cx.notify();
                        } else if let Some(text) = item.text() {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                if PairingQr::parse(trimmed).is_ok() {
                                    self.pair_uri_draft = trimmed.to_string();
                                    self.pair_uri_error = None;
                                    self.qr_tab = 1;
                                    self.qr_open = true;
                                    self.show_toast(
                                        "Pairing URI detected: confirm to pair",
                                        ToastKind::Info,
                                        cx,
                                    );
                                    cx.notify();
                                } else {
                                    self.open_text_composer(text, cx);
                                }
                            }
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        match ks.key.as_str() {
            "f5" => {
                self.refresh_devices(cx);
            }
            "escape" => {
                if self.state.offer.is_some() {
                    self.respond_offer(false, cx);
                } else if self.state.text_offer.is_some() {
                    self.respond_text_offer(false, cx);
                } else if self.update_modal_open {
                    if !matches!(
                        self.update_state,
                        UpdateUiState::Downloading { .. } | UpdateUiState::Installing { .. }
                    ) {
                        self.update_modal_open = false;
                        cx.notify();
                    }
                } else if self.legal_open {
                    self.legal_open = false;
                    cx.notify();
                } else if self.settings_open {
                    self.settings_open = false;
                    cx.notify();
                } else if self.web_drop_open {
                    self.web_drop_open = false;
                    cx.notify();
                } else if self.qr_open {
                    self.qr_open = false;
                    cx.notify();
                } else if self.forget_confirm_id.is_some() {
                    self.forget_confirm_id = None;
                    cx.notify();
                }
            }
            "enter" if self.state.offer.is_some() => {
                self.respond_offer(true, cx);
            }
            _ => {}
        }
    }
}

fn card(pal: Palette) -> Div {
    div()
        .rounded_2xl()
        .border_1()
        .border_color(pal.border_subtle)
        .bg(pal.bg_surface)
        .p_4()
}

fn primary_btn(id: impl Into<gpui::ElementId>, pal: Palette) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .cursor_pointer()
        .rounded_lg()
        .bg(pal.accent_primary)
        .hover(move |s| s.bg(pal.accent_hover))
        .px_3()
        .py(px(6.))
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(0xFFFFFF))
        .flex()
        .items_center()
        .gap_1p5()
}

fn secondary_btn(id: impl Into<gpui::ElementId>, pal: Palette) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .cursor_pointer()
        .rounded_lg()
        .border_1()
        .border_color(pal.border_subtle)
        .bg(pal.bg_subtle)
        .hover(move |s| s.bg(pal.bg_hover).border_color(pal.border_strong))
        .px_3()
        .py(px(6.))
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(pal.text_primary)
        .flex()
        .items_center()
        .gap_1p5()
}

impl Render for AeroApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_qr_image();
        self.ensure_web_drop_qr_image();
        let pal = self.palette(window);

        let mut root = div()
            .id("aero-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.queue_paths_async(paths.0.iter().cloned().collect(), cx);
            }))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(pal.bg_canvas)
            .text_color(pal.text_primary)
            .font_family(if cfg!(target_os = "windows") {
                "Segoe UI"
            } else {
                "sans-serif"
            })
            .text_sm();

        // 44px seamless custom titlebar with native Win11 drag & Snap Layouts control areas.
        root = root.child(self.titlebar(pal, cx));

        if let Some(err) = &self.startup_error {
            root = root.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .child(
                        card(pal).w(px(480.)).child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.status_danger)
                                        .child("Couldn't start aerodrop"),
                                )
                                    .child(
                                        div()
                                            .text_color(pal.text_primary)
                                            .child(format!("{err}: is another instance running?")),
                                    )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(pal.text_muted)
                                        .child("Close the other instance, then relaunch aerodrop."),
                                ),
                        ),
                    ),
            );
            return root;
        }

        // Main asymmetric two-column stage (62% Drop Canvas + Flight Deck / 38% Devices Radar).
        let left = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(self.send_card(pal, cx))
            .child(self.flight_deck_card(pal, cx));

        let right = div()
            .w(px(340.))
            .flex_none()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(self.devices_card(pal, cx));

        root = root.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .gap_3p5()
                .px_5()
                .py_4()
                .child(left)
                .child(right),
        );

        // Minimal bottom status strip with clickable device-rename pill.
        let dev_name_label = self.device_name.clone();
        root = root.child(
            div()
                .px_5()
                .py_2()
                .border_t_1()
                .border_color(pal.titlebar_border)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .text_xs()
                .text_color(pal.text_muted)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(format!(
                            "Saving to {}  ·  {} paired  ·",
                            self.downloads.display(),
                            self.state.trusted.len()
                        ))
                        .child(
                            div()
                                .id("rename-device-pill")
                                .cursor_pointer()
                                .px_2()
                                .py(px(2.))
                                .rounded_md()
                                .border_1()
                                .border_color(pal.border_subtle)
                                .bg(pal.bg_subtle)
                                .hover(move |s| s.border_color(pal.border_strong).bg(pal.bg_hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .text_color(pal.text_primary)
                                .child(dev_name_label)
                                .child(
                                    svg()
                                        .data(icons::ICON_EDIT)
                                        .size(px(11.))
                                        .text_color(pal.text_muted),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.rename_draft = this.device_name.clone();
                                    this.rename_error = None;
                                    this.rename_open = true;
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                })),
                        ),
                )
                .child("Ctrl+O files  ·  Ctrl+D folder  ·  Ctrl+V paste  ·  Esc close"),
        );

        // Floating pill toast overlay (zero layout shift).
        if let Some((msg, _)) = &self.state.toast {
            let dot_color = match self.state.toast_kind.unwrap_or(ToastKind::Info) {
                ToastKind::Success => pal.status_online,
                ToastKind::Warning => pal.status_warning,
                ToastKind::Error => pal.status_danger,
                ToastKind::Info => pal.accent_primary,
            };
            let msg = msg.clone();
            root = root.child(
                div()
                    .absolute()
                    .top(px(54.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .rounded_full()
                            .border_1()
                            .border_color(pal.border_strong)
                            .bg(pal.bg_elevated)
                            .px_4()
                            .py(px(7.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2p5()
                            .shadow_lg()
                            .child(div().size(px(8.)).rounded_full().bg(dot_color).flex_none())
                            .child(div().text_xs().text_color(pal.text_primary).child(msg))
                            .child(
                                div()
                                    .id("toast-dismiss")
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .hover(move |s| s.text_color(pal.text_primary))
                                    .child("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.toast = None;
                                        this.state.toast_kind = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        // On-demand Pair QR popover overlay.
        if self.qr_open {
            root = root.child(self.qr_popover(pal, cx));
        }

        // Temporary Guest Web Drop QR modal overlay.
        if self.web_drop_open {
            root = root.child(self.web_drop_modal(pal, cx));
        }

        // Rename own device modal overlay.
        if self.rename_open {
            root = root.child(self.rename_modal(pal, cx));
        }

        // Manual peer IP / VPN address modal overlay.
        if self.manual_ip_target_id.is_some() {
            root = root.child(self.manual_ip_modal(pal, cx));
        }

        // Settings modal overlay.
        if self.settings_open {
            root = root.child(self.settings_modal(pal, cx));
        }

        // Legal notices and GPLv3 license modal overlay.
        if self.legal_open {
            root = root.child(self.legal_modal(pal, cx));
        }

        // App updater modal overlay.
        if self.update_modal_open {
            root = root.child(self.update_modal(pal, cx));
        }

        // Send text / link modal overlay.
        if self.text_send_open {
            root = root.child(self.text_send_modal(pal, cx));
        }

        // Incoming text drop offer modal overlay.
        if let Some(toffer) = self.state.text_offer.clone() {
            root = root.child(self.text_offer_modal(toffer, pal, cx));
        }

        // Incoming transfer offer modal overlay with live 60 s countdown ring.
        if let Some(offer) = self.state.offer.clone() {
            root = root.child(self.offer_modal(offer, pal, cx));
        }

        root
    }
}

impl AeroApp {
    fn titlebar(&self, pal: Palette, cx: &mut Context<Self>) -> Div {
        let theme_icon = match self.prefs.theme {
            ThemeMode::System => icons::ICON_MONITOR,
            ThemeMode::Dark => icons::ICON_MOON,
            ThemeMode::Light => icons::ICON_SUN,
        };
        let status_label = match self.state.qr.as_ref().map(|q| q.addr).or(self.state.listening) {
            Some(addr) => format!("Ready · {addr}"),
            None => "Starting…".to_string(),
        };
        let downloads_path = self.downloads.clone();
        let available_version = match &self.update_state {
            UpdateUiState::Available(info) => Some(info.version.to_string()),
            _ => None,
        };

        let mut bar = div()
            .h(px(44.))
            .flex_none()
            .pl_4()
            .border_b_1()
            .border_color(pal.titlebar_border)
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            // Brand cluster (draggable area)
            .child(
                div()
                    .window_control_area(WindowControlArea::Drag)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(img(self.brand_image.clone()).size(px(20.)).rounded(px(5.)))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text_primary)
                            .child("aerodrop"),
                    ),
            )
            // Clickable version pill kept outside the drag region so clicks register.
            .child(
                div()
                    .id("tb-version")
                    .cursor_pointer()
                    .px_1p5()
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(pal.bg_subtle)
                    .border_1()
                    .border_color(pal.border_subtle)
                    .hover(move |s| s.border_color(pal.border_strong).bg(pal.bg_hover))
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_modal_open = true;
                        cx.notify();
                    })),
            );

        if let Some(ver) = available_version {
            bar = bar.child(
                div()
                    .id("tb-update-pill")
                    .cursor_pointer()
                    .px_2()
                    .py(px(2.))
                    .rounded_full()
                    .bg(pal.accent_soft)
                    .border_1()
                    .border_color(pal.accent_primary)
                    .hover(move |s| s.bg(pal.accent_hover))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent_cyan)
                    .child(
                        svg()
                            .data(icons::ICON_DOWNLOAD)
                            .size(px(11.))
                            .text_color(pal.accent_cyan),
                    )
                    .child(format!("Update v{ver}"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_modal_open = true;
                        cx.notify();
                    })),
            );
        }

        if self.state.dnd {
            bar = bar.child(
                div()
                    .id("tb-dnd-pill")
                    .cursor_pointer()
                    .px_2()
                    .py(px(2.))
                    .rounded_full()
                    .bg(pal.status_warning_soft)
                    .border_1()
                    .border_color(pal.status_warning)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.status_warning)
                    .child("DND")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_dnd(cx);
                    })),
            );
        }

        bar.child(
            div()
                .window_control_area(WindowControlArea::Drag)
                .ml_1()
                .px_2p5()
                .py(px(3.))
                .rounded_full()
                .bg(if self.state.listening.is_some() {
                    pal.status_online_soft
                } else {
                    pal.bg_subtle
                })
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .size(px(7.))
                        .rounded_full()
                        .bg(if self.state.listening.is_some() {
                            pal.status_online
                        } else {
                            pal.status_warning
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if self.state.listening.is_some() {
                            pal.status_online
                        } else {
                            pal.text_muted
                        })
                        .child(status_label),
                ),
        )
        // Flexible native drag region
        .child(
            div()
                .window_control_area(WindowControlArea::Drag)
                .flex_1()
                .h_full(),
        )
        // Action pills
        .child({
            let active = self.state.web_drop.is_some();
            secondary_btn("tb-web-drop", pal)
                .px_2p5()
                .py(px(4.))
                .text_xs()
                .when(active, |el| {
                    el.bg(pal.accent_soft)
                        .border_color(pal.accent_primary)
                        .text_color(pal.accent_cyan)
                })
                .child(
                    svg()
                        .data(icons::ICON_GLOBE)
                        .size(px(13.))
                        .text_color(if active {
                            pal.accent_cyan
                        } else {
                            pal.text_primary
                        }),
                )
                .when(active, |el| {
                    el.child(div().size(px(6.)).rounded_full().bg(pal.status_online))
                })
                .child("Web Drop")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.web_drop_open = true;
                    if this.state.web_drop.is_none() {
                        this.start_or_restart_web_drop(cx);
                    }
                    cx.notify();
                }))
        })
        .child(
            secondary_btn("tb-pair", pal)
                .px_2p5()
                .py(px(4.))
                .text_xs()
                .child(svg().data(icons::ICON_QR).size(px(13.)).text_color(pal.text_primary))
                .child("Pair")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.qr_open = !this.qr_open;
                    if this.qr_open {
                        if let Some(h) = &this.handle {
                            this.state.qr = Some(h.pairing_qr());
                        }
                    }
                    cx.notify();
                })),
        )
        .child(
            secondary_btn("tb-theme", pal)
                .px_2()
                .py(px(4.))
                .text_xs()
                .child(svg().data(theme_icon).size(px(13.)).text_color(pal.text_primary))
                .child(self.prefs.theme.label())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cycle_theme(cx);
                })),
        )
        .child(
            secondary_btn("tb-downloads", pal)
                .px_2p5()
                .py(px(4.))
                .text_xs()
                .child(svg().data(icons::ICON_FOLDER).size(px(13.)).text_color(pal.text_primary))
                .child("Downloads")
                .on_click(cx.listener(move |_, _, _, _| {
                    open_folder(&downloads_path);
                })),
        )
        .child(
            secondary_btn("tb-settings", pal)
                .px_2()
                .py(px(4.))
                .text_xs()
                .child(
                    svg()
                        .data(icons::ICON_SETTINGS)
                        .size(px(13.))
                        .text_color(pal.text_primary),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_settings(cx);
                })),
        )
        // Native-feeling Windows 11 caption controls (Min / Max / Close with Snap Layouts)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .h_full()
                .ml_1()
                .child(
                    div()
                        .id("win-min")
                        .window_control_area(WindowControlArea::Min)
                        .w(px(42.))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(pal.bg_hover))
                        .child(
                            svg()
                                .data(icons::ICON_MINIMIZE)
                                .size(px(12.))
                                .text_color(pal.text_secondary),
                        ),
                )
                .child(
                    div()
                        .id("win-max")
                        .window_control_area(WindowControlArea::Max)
                        .w(px(42.))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(pal.bg_hover))
                        .child(
                            svg()
                                .data(icons::ICON_MAXIMIZE)
                                .size(px(11.))
                                .text_color(pal.text_secondary),
                        ),
                )
                .child(
                    div()
                        .id("win-close")
                        .window_control_area(WindowControlArea::Close)
                        .w(px(44.))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(rgb(0xE81123)))
                        .child(
                            svg()
                                .data(icons::ICON_CLOSE)
                                .size(px(12.))
                                .text_color(pal.text_secondary),
                        ),
                ),
        )
    }

    fn send_card(&mut self, pal: Palette, cx: &mut Context<Self>) -> Div {
        let has_queue = !self.state.queue.is_empty();
        let total = self.state.queue_total();
        let sizing = self.state.queue_has_sizing();
        let queue_len = self.state.queue.len();

        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text_primary)
                            .child("Drop Canvas"),
                    )
                    .when(has_queue, |el| {
                        let summary = if sizing {
                            format!("{queue_len} item(s) · measuring…")
                        } else {
                            format!("{queue_len} item(s) · {}", fmt_bytes(total))
                        };
                        el.child(
                            div()
                                .px_2()
                                .py(px(2.))
                                .rounded_full()
                                .bg(pal.accent_soft)
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.accent_primary)
                                .child(summary),
                        )
                    }),
            );

        let mut btn_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(
                primary_btn("add-files", pal)
                    .px_2p5()
                    .py(px(4.))
                    .text_xs()
                    .child("+ Files")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_files_async(None, cx);
                    })),
            )
            .child(
                secondary_btn("add-folder", pal)
                    .px_2p5()
                    .py(px(4.))
                    .text_xs()
                    .child("+ Folder")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_folder_async(cx);
                    })),
            )
            .child(
                secondary_btn("add-text", pal)
                    .px_2p5()
                    .py(px(4.))
                    .text_xs()
                    .child("+ Text")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.open_text_composer(String::new(), cx);
                    })),
            );
        if has_queue {
            btn_row = btn_row.child(
                secondary_btn("clear-queue", pal)
                    .px_2p5()
                    .py(px(4.))
                    .text_xs()
                    .text_color(pal.status_danger)
                    .child("Clear")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.clear_queue();
                        this.queue_thumbs.clear();
                        cx.notify();
                    })),
            );
        }
        header = header.child(btn_row);

        // Magnetic drop zone morphs smoothly between hero (empty) and compact strip (queued).
        let dropzone = div()
            .id("dropzone")
            .rounded_xl()
            .border_2()
            .border_dashed()
            .border_color(pal.border_strong)
            .bg(pal.bg_subtle)
            .drag_over::<ExternalPaths>(move |s, _, _, _| {
                s.border_color(pal.accent_cyan).bg(pal.accent_soft)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.queue_paths_async(paths.0.iter().cloned().collect(), cx);
            }))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .when(!has_queue, |el| {
                el.py_9()
                    .gap_2()
                    .child(
                        div()
                            .size(px(42.))
                            .rounded_xl()
                            .bg(pal.accent_soft)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .data(icons::ICON_UPLOAD)
                                    .size(px(20.))
                                    .text_color(pal.accent_primary),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text_primary)
                            .child("Drop files or folders anywhere here"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child("Drop files here, or directly onto any device card"),
                    )
            })
            .when(has_queue, |el| {
                el.px_3()
                    .py_2()
                    .flex_row()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child("+ Drop more files or folders to add to queue"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.accent_primary)
                            .child("Pick a device → Send"),
                    )
            });

        let mut col = div().flex().flex_col().gap_3().child(header).child(dropzone);

        // Virtualized O(1) queue list so dropping 100+ items stays 120 Hz smooth.
        if has_queue {
            let list_h = (queue_len as f32 * 40.0).clamp(40.0, 148.0);
            let qlist = uniform_list(
                "queue-list",
                queue_len,
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    let mut out = Vec::with_capacity(range.len());
                    for i in range {
                        let Some(item) = this.state.queue.get(i).cloned() else {
                            continue;
                        };
                        let item_id = item.id;
                        let icon = file_kind_icon(item.kind);
                        let thumb = this.queue_thumbs.get(&item_id).cloned();
                        let sz_label = if item.sizing {
                            "measuring…".to_string()
                        } else {
                            fmt_bytes(item.size)
                        };
                        out.push(
                            div()
                                .id(gpui::ElementId::Name(format!("q-row-{item_id}").into()))
                                .h(px(36.))
                                .mb_1()
                                .px_2p5()
                                .rounded_lg()
                                .bg(pal.bg_subtle)
                                .border_1()
                                .border_color(pal.border_subtle)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .size(px(24.))
                                        .rounded_md()
                                        .bg(pal.accent_soft)
                                        .overflow_hidden()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .flex_none()
                                        .child(match thumb {
                                            Some(im) => img(im)
                                                .size(px(24.))
                                                .rounded_md()
                                                .into_any_element(),
                                            None => svg()
                                                .data(icon)
                                                .size(px(13.))
                                                .text_color(pal.accent_primary)
                                                .into_any_element(),
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text_primary)
                                        .child(item.name),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(pal.text_muted)
                                        .flex_none()
                                        .child(sz_label),
                                )
                                .child(
                                    div()
                                        .id(gpui::ElementId::Name(
                                            format!("q-rm-{item_id}").into(),
                                        ))
                                        .cursor_pointer()
                                        .size(px(22.))
                                        .rounded_md()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(move |s| s.bg(pal.status_danger_soft))
                                        .child(
                                            svg()
                                                .data(icons::ICON_X)
                                                .size(px(12.))
                                                .text_color(pal.text_muted),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.remove_queue_by_id(item_id);
                                            this.queue_thumbs.remove(&item_id);
                                            cx.notify();
                                        })),
                                ),
                        );
                    }
                    out
                }),
            )
            .h(px(list_h));
            col = col.child(qlist);
        }

        card(pal).child(col)
    }

    fn flight_deck_card(&mut self, pal: Palette, cx: &mut Context<Self>) -> Div {
        let now = Instant::now();
        let active_count = self
            .state
            .transfers
            .iter()
            .filter(|t| t.finished.is_none())
            .count();
        let status_badge = if active_count > 0 {
            format!("{active_count} active")
        } else {
            "Idle".to_string()
        };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child("Flight Deck"),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_full()
                                    .bg(if active_count > 0 {
                                        pal.accent_soft
                                    } else {
                                        pal.bg_subtle
                                    })
                                    .text_xs()
                                    .text_color(if active_count > 0 {
                                        pal.accent_primary
                                    } else {
                                        pal.text_muted
                                    })
                                    .child(status_badge),
                            ),
                    )
                    .child(
                        div()
                            .id("telemetry-toggle")
                            .cursor_pointer()
                            .px_2()
                            .py(px(3.))
                            .rounded_md()
                            .bg(pal.bg_subtle)
                            .border_1()
                            .border_color(pal.border_subtle)
                            .hover(move |s| s.border_color(pal.border_strong))
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child("Hyper-Drop v4 · TLS 1.3 · BLAKE3 · LZ4")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.telemetry_open = !this.telemetry_open;
                                cx.notify();
                            })),
                    ),
            );

        if self.telemetry_open {
            col = col.child(
                div()
                    .rounded_xl()
                    .bg(pal.bg_subtle)
                    .border_1()
                    .border_color(pal.border_subtle)
                    .px_3()
                    .py_2()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child("TLS 1.3 · Pinned SHA-256")
                    .child("Inline ≤2 MiB · LZ4")
                    .child("24-stream · BLAKE3"),
            );
        }

        // Active transfer spotlight rows with Cancel, spring progress + GPU sparkline.
        let mut has_any = false;
        let active_rows: Vec<_> = self
            .state
            .transfers
            .iter()
            .filter(|t| t.finished.is_none())
            .cloned()
            .collect();
        for t in active_rows {
            has_any = true;
            let tid = t.id;
            let frac = (t.percent() / 100.0) as f32;
            let speed = t.speed_mbps(now);
            let dir_icon = if t.direction == Direction::Incoming {
                icons::ICON_ARROW_DOWN
            } else {
                icons::ICON_ARROW_UP
            };
            let dir_label = if t.direction == Direction::Incoming {
                "Receiving"
            } else {
                "Sending"
            };
            let eta_label = match t.eta_secs(now) {
                Some(s) if s >= 1.0 => format!("{s:.0}s left"),
                Some(_) => "Finishing…".to_string(),
                None => "Calculating ETA…".to_string(),
            };
            let waiting_code = if t.direction == Direction::Outgoing && t.bytes == 0 {
                t.verification_code.clone()
            } else {
                None
            };
            let file_summary = match (t.files.is_empty(), waiting_code) {
                (true, Some(code)) => Some(format!("Waiting for accept · Code {code}")),
                (false, Some(code)) => Some(format!(
                    "{} · Waiting for accept (Code {code})",
                    summarize_files(&t.files)
                )),
                (false, None) => Some(summarize_files(&t.files)),
                (true, None) => None,
            };
            let row_id = format!("prog-{}-{}", t.id, t.direction as u8);
            let cancel_id = gpui::ElementId::Name(format!("cancel-{tid}-{}", t.direction as u8).into());

            col = col.child(
                div()
                    .rounded_xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_subtle)
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .px_2()
                                            .py(px(2.))
                                            .rounded_full()
                                            .bg(pal.accent_soft)
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_xs()
                                            .text_color(pal.accent_primary)
                                            .child(
                                                svg()
                                                    .data(dir_icon)
                                                    .size(px(11.))
                                                    .text_color(pal.accent_primary),
                                            )
                                            .child(dir_label),
                                    )
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(t.target.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .flex_none()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.accent_cyan)
                                            .child(format!("{speed:.1} MB/s")),
                                    )
                                    .child(
                                        div()
                                            .id(cancel_id)
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(3.))
                                            .rounded_lg()
                                            .bg(pal.status_danger_soft)
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.status_danger)
                                            .hover(move |s| s.bg(pal.status_danger).text_color(rgb(0xFFFFFF)))
                                            .child("Cancel")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(h) = &this.handle {
                                                    h.cancel_transfer(tid);
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .when_some(file_summary, |el, summary| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(pal.text_secondary)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(summary),
                        )
                    })
                    // Spring-smoothed cobalt → cyan progress bar.
                    .child(
                        div()
                            .w_full()
                            .h(px(8.))
                            .rounded_full()
                            .bg(pal.track)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(linear_gradient(
                                        90.0,
                                        linear_color_stop(pal.accent_primary, 0.0),
                                        linear_color_stop(pal.accent_cyan, 1.0),
                                    ))
                                    .with_spring(
                                        gpui::ElementId::Name(row_id.into()),
                                        SpringAnimation::new(motion::FLUID).to(frac),
                                        |el, v| el.w(relative(v.clamp(0.0, 1.0))),
                                    ),
                            ),
                    )
                    .child(widgets::sparkline(&t.spark_samples, pal))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child(format!(
                                "{} / {} ({:.0}%)",
                                fmt_bytes(t.bytes),
                                fmt_bytes(t.total),
                                frac * 100.0
                            ))
                            .child(eta_label),
                    ),
            );
        }

        // Latest received text highlight card with Copy / Open URL / Dismiss actions.
        if let Some((from_name, text)) = self.state.latest_received_text.clone() {
            has_any = true;
            let preview: String = text.chars().take(240).collect();
            let detected_url = history::extract_first_http_url(&text);
            let copy_text = text.clone();
            let mut actions = div().flex().flex_row().items_center().gap_1p5();
            actions = actions.child(
                primary_btn("rx-text-copy", pal)
                    .px_2p5()
                    .py(px(3.))
                    .text_xs()
                    .child("Copy")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        this.show_toast("Copied text to clipboard", ToastKind::Success, cx);
                    })),
            );
            if let Some(url) = detected_url {
                actions = actions.child(
                    secondary_btn("rx-text-open", pal)
                        .px_2p5()
                        .py(px(3.))
                        .text_xs()
                        .child("Open URL")
                        .on_click(cx.listener(move |_, _, _, _| {
                            open_external_url(&url);
                        })),
                );
            }
            actions = actions.child(
                secondary_btn("rx-text-dismiss", pal)
                    .px_2()
                    .py(px(3.))
                    .text_xs()
                    .child("Dismiss")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.latest_received_text = None;
                        cx.notify();
                    })),
            );
            col = col.child(
                div()
                    .rounded_xl()
                    .border_1()
                    .border_color(pal.accent_primary)
                    .bg(pal.accent_soft)
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.accent_cyan)
                                    .child(format!("Text from {from_name}")),
                            )
                            .child(actions),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_primary)
                            .child(preview),
                    ),
            );
        }

        // Persistent recent activity rows with transferred file names and text snippets.
        if !self.state.history.is_empty() {
            has_any = true;
            let mut hcol = div()
                .flex()
                .flex_col()
                .gap_1p5()
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.text_muted)
                                .child(format!("HISTORY ({})", self.state.history.len())),
                        )
                        .child(
                            div()
                                .id("hist-clear")
                                .cursor_pointer()
                                .text_xs()
                                .text_color(pal.text_muted)
                                .hover(move |s| s.text_color(pal.status_danger))
                                .child("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.clear_history();
                                    this.state.history_dirty = false;
                                    history::save_history(&this.config_dir, &this.state.history);
                                    cx.notify();
                                })),
                        ),
                );
            for (idx, entry) in self.state.history.iter().take(25).enumerate() {
                let is_incoming = entry.direction == HistoryDirection::Incoming;
                let arrow = if is_incoming { "↓" } else { "↑" };
                let is_cancelled =
                    !entry.ok && entry.message.to_ascii_lowercase().contains("cancel");
                let is_text = entry.kind == HistoryKind::Text;
                let headline = if is_text {
                    entry
                        .text
                        .as_deref()
                        .map(|t| t.replace(['\r', '\n'], " ").chars().take(64).collect::<String>())
                        .unwrap_or_else(|| "Text".to_string())
                } else if entry.files.is_empty() {
                    format!("{arrow} {}", entry.target)
                } else {
                    summarize_files(&entry.files)
                };
                let subtitle = if is_text {
                    if entry.ok {
                        format!("{arrow} {} · Text · {}", entry.target, fmt_bytes(entry.bytes))
                    } else {
                        format!("{arrow} {} · Failed: {}", entry.target, entry.message)
                    }
                } else if entry.ok {
                    match entry.avg_mbps {
                        Some(avg) => format!(
                            "{arrow} {} · {} · avg {avg:.1} MB/s · BLAKE3 OK",
                            entry.target,
                            fmt_bytes(entry.bytes)
                        ),
                        None => format!("{arrow} {} · {} · BLAKE3 OK", entry.target, fmt_bytes(entry.bytes)),
                    }
                } else if is_cancelled {
                    format!("{arrow} {} · {} transferred before cancel", entry.target, fmt_bytes(entry.bytes))
                } else {
                    format!("{arrow} {} · Failed: {}", entry.target, entry.message)
                };
                let chip_bg = if entry.ok {
                    pal.status_online_soft
                } else if is_cancelled {
                    pal.status_warning_soft
                } else {
                    pal.status_danger_soft
                };
                let chip_fg = if entry.ok {
                    pal.status_online
                } else if is_cancelled {
                    pal.status_warning
                } else {
                    pal.status_danger
                };
                let chip_label = if entry.ok {
                    if is_text { "Text" } else { "Verified" }
                } else if is_cancelled {
                    "Cancelled"
                } else {
                    "Failed"
                };
                let dl_path = self.downloads.clone();
                let entry_text = entry.text.clone();
                let entry_url = entry_text
                    .as_deref()
                    .and_then(history::extract_first_http_url);
                let resend_paths: Vec<PathBuf> = entry
                    .source_paths
                    .iter()
                    .filter(|p| p.exists())
                    .cloned()
                    .collect();
                let resend_target = entry.target_device_id.clone();

                let mut row_actions = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_none()
                    .child(
                        div()
                            .px_2()
                            .py(px(2.))
                            .rounded_full()
                            .bg(chip_bg)
                            .text_xs()
                            .text_color(chip_fg)
                            .child(chip_label),
                    );
                if is_text {
                    if let Some(txt) = entry_text {
                        let copy_t = txt.clone();
                        row_actions = row_actions.child(
                            div()
                                .id(gpui::ElementId::Name(format!("hist-copy-{idx}").into()))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(pal.accent_primary)
                                .child("Copy")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_t.clone()));
                                    this.show_toast("Copied to clipboard", ToastKind::Success, cx);
                                })),
                        );
                        if let Some(url) = entry_url {
                            row_actions = row_actions.child(
                                div()
                                    .id(gpui::ElementId::Name(format!("hist-url-{idx}").into()))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(pal.accent_cyan)
                                    .child("Open")
                                    .on_click(cx.listener(move |_, _, _, _| {
                                        open_external_url(&url);
                                    })),
                            );
                        }
                        if !is_incoming {
                            row_actions = row_actions.child(
                                div()
                                    .id(gpui::ElementId::Name(format!("hist-resend-txt-{idx}").into()))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(pal.text_secondary)
                                    .child("Re-send")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        if let Some(id) = resend_target.clone() {
                                            this.text_target_id = Some(id);
                                        }
                                        this.open_text_composer(txt.clone(), cx);
                                    })),
                            );
                        }
                    }
                } else if entry.ok && is_incoming {
                    row_actions = row_actions.child(
                        div()
                            .id(gpui::ElementId::Name(format!("hist-open-{idx}").into()))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(pal.accent_primary)
                            .child("Open")
                            .on_click(cx.listener(move |_, _, _, _| {
                                open_folder(&dl_path);
                            })),
                    );
                } else if !is_incoming && !resend_paths.is_empty() {
                    row_actions = row_actions.child(
                        div()
                            .id(gpui::ElementId::Name(format!("hist-resend-{idx}").into()))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(pal.accent_primary)
                            .child("Re-send")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(target_id) = resend_target.clone() {
                                    if let Some(h) = &this.handle {
                                        this.state.record_outbound_paths(&target_id, resend_paths.clone());
                                        h.send_files(target_id, resend_paths.clone());
                                        cx.notify();
                                        return;
                                    }
                                }
                                this.queue_paths_async(resend_paths.clone(), cx);
                            })),
                    );
                }

                hcol = hcol.child(
                    div()
                        .rounded_xl()
                        .border_1()
                        .border_color(pal.border_subtle)
                        .bg(pal.bg_subtle)
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.text_primary)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(headline),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if entry.ok {
                                            pal.text_muted
                                        } else if is_cancelled {
                                            pal.status_warning
                                        } else {
                                            pal.status_danger
                                        })
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(subtitle),
                                ),
                        )
                        .child(row_actions),
                );
            }
            col = col.child(hcol);
        }

        if !has_any {
            col = col.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text_secondary)
                            .child("Ready for high-speed LAN transfers"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child("Active transfers show live throughput sparklines & ETA here."),
                    ),
            );
        }

        card(pal).flex_1().min_h_0().flex().flex_col().child(
            div()
                .id("flight-deck-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(col),
        )
    }

    fn devices_card(&mut self, pal: Palette, cx: &mut Context<Self>) -> Div {
        let online_count = self
            .state
            .trusted
            .iter()
            .filter(|d| self.state.is_online(&d.device_id))
            .count();
        let trusted_ids: Vec<String> = self
            .state
            .trusted
            .iter()
            .map(|t| t.device_id.clone())
            .collect();
        let nearby: Vec<_> = self
            .state
            .peers
            .iter()
            .filter(|p| !trusted_ids.iter().any(|id| id == &p.device_id))
            .cloned()
            .collect();
        let ready_count = online_count + nearby.len();
        let vis_mode = self.state.receive_mode;
        let (vis_bg, vis_fg) = match vis_mode {
            ReceiveMode::Everyone => (pal.status_online_soft, pal.status_online),
            ReceiveMode::EveryoneTenMin => (pal.status_warning_soft, pal.status_warning),
            ReceiveMode::PairedOnly => (pal.bg_subtle, pal.text_muted),
        };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child("Devices"),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_full()
                                    .bg(if ready_count > 0 {
                                        pal.status_online_soft
                                    } else {
                                        pal.bg_subtle
                                    })
                                    .text_xs()
                                    .text_color(if ready_count > 0 {
                                        pal.status_online
                                    } else {
                                        pal.text_muted
                                    })
                                    .child(format!("{ready_count} ready")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .flex_none()
                            .child(
                                div()
                                    .id("devices-visibility")
                                    .cursor_pointer()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py(px(3.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(pal.border_subtle)
                                    .hover(move |s| s.border_color(pal.border_strong))
                                    .bg(vis_bg)
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(vis_fg)
                                    .child(vis_mode.label())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cycle_receive_mode(cx);
                                    })),
                            )
                            .child(
                                secondary_btn("devices-refresh", pal)
                                    .px_2()
                                    .py(px(3.))
                                    .text_xs()
                                    .child(
                                        svg()
                                            .data(icons::ICON_REFRESH)
                                            .size(px(12.))
                                            .text_color(if self.state.refreshing_peers {
                                                pal.accent_primary
                                            } else {
                                                pal.text_primary
                                            }),
                                    )
                                    .child(if self.state.refreshing_peers {
                                        "Checking…"
                                    } else {
                                        "Refresh"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_devices(cx);
                                    })),
                            ),
                    ),
            );

        if self.state.trusted.is_empty() && nearby.is_empty() {
            col = col.child(
                div()
                    .rounded_xl()
                    .border_1()
                    .border_dashed()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_subtle)
                    .p_5()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        svg()
                            .data(icons::ICON_QR)
                            .size(px(26.))
                            .text_color(pal.accent_primary),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text_primary)
                            .child("No devices found yet"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child("Open aerodrop on another device on the same Wi-Fi to send instantly, or pair via QR code."),
                    )
                    .child(
                        primary_btn("empty-pair-btn", pal)
                            .mt_1()
                            .px_3()
                            .py(px(5.))
                            .text_xs()
                            .child("Show Pair QR")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(h) = &this.handle {
                                    this.state.qr = Some(h.pairing_qr());
                                }
                                this.qr_open = true;
                                cx.notify();
                            })),
                    ),
            );
        }

        let queue_nonempty = !self.state.queue.is_empty();
        for dev in self.state.trusted.clone() {
            let online = self.state.is_online(&dev.device_id);
            let confirming_forget = self.forget_confirm_id.as_deref() == Some(dev.device_id.as_str());
            let target_id = dev.device_id.clone();
            let drop_target_id = dev.device_id.clone();
            let text_target_id = dev.device_id.clone();
            let aa_target = dev.device_id.clone();
            let aa_on = dev.auto_accept;
            let forget_target = dev.device_id.clone();
            let ip_target_id = dev.device_id.clone();
            let ip_target_name = dev.name.clone();
            let ip_current = dev.manual_addr.map(|a| a.to_string()).unwrap_or_default();
            let has_custom_opts =
                dev.manual_addr.is_some() || dev.receive_dir.is_some() || dev.auto_copy_text;
            let card_id = gpui::ElementId::Name(format!("paired-card-{}", dev.device_id).into());
            let send_id = gpui::ElementId::Name(format!("send-{}", dev.device_id).into());
            let text_id = gpui::ElementId::Name(format!("paired-text-{}", dev.device_id).into());
            let aa_id = gpui::ElementId::Name(format!("aa-{}", dev.device_id).into());
            let thumb_id = gpui::ElementId::Name(format!("aa-thumb-{}", dev.device_id).into());
            let ip_id = gpui::ElementId::Name(format!("ip-{}", dev.device_id).into());
            let forget_id = gpui::ElementId::Name(format!("forget-{}", dev.device_id).into());

            let send_btn = if queue_nonempty && online {
                primary_btn(send_id, pal)
                    .px_3()
                    .py(px(5.))
                    .text_xs()
                    .child("Send")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_queued_items_to(target_id.clone(), cx);
                    }))
            } else if queue_nonempty {
                secondary_btn(send_id, pal)
                    .px_3()
                    .py(px(5.))
                    .text_xs()
                    .child("Send")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_queued_items_to(target_id.clone(), cx);
                    }))
            } else {
                // Smart shortcut: no dead disabled button when queue is empty!
                secondary_btn(send_id, pal)
                    .px_2p5()
                    .py(px(5.))
                    .text_xs()
                    .child("Pick & Send")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_files_async(Some(target_id.clone()), cx);
                    }))
            };

            let status_text = if online {
                "Online · Drop files here".to_string()
            } else if let Some(manual) = dev.manual_addr {
                format!("Manual · {manual}")
            } else if dev.last_addr.is_some() {
                "Offline · last IP ready".to_string()
            } else {
                "Offline".to_string()
            };

            col = col.child(
                div()
                    .id(card_id)
                    .rounded_xl()
                    .border_1()
                    .border_color(pal.border_subtle)
                    .bg(pal.bg_subtle)
                    .drag_over::<ExternalPaths>(move |s, _, _, _| {
                        s.border_color(pal.accent_primary).bg(pal.accent_soft)
                    })
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                        this.send_paths_to(
                            drop_target_id.clone(),
                            paths.0.iter().cloned().collect(),
                            cx,
                        );
                    }))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .relative()
                                    .size(px(36.))
                                    .rounded_xl()
                                    .bg(pal.bg_elevated)
                                    .border_1()
                                    .border_color(pal.border_subtle)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_none()
                                    .child(
                                        svg()
                                            .data(infer_device_icon(&dev.name))
                                            .size(px(16.))
                                            .text_color(if online {
                                                pal.accent_primary
                                            } else {
                                                pal.text_muted
                                            }),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .bottom(px(-2.))
                                            .right(px(-2.))
                                            .size(px(11.))
                                            .rounded_full()
                                            .border_2()
                                            .border_color(pal.bg_surface_solid)
                                            .bg(if online {
                                                pal.status_online
                                            } else {
                                                pal.text_muted
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(dev.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if online {
                                                pal.status_online
                                            } else {
                                                pal.status_warning
                                            })
                                            .child(status_text),
                                    ),
                            )
                            .child(send_btn),
                    )
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(pal.border_subtle)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .id(aa_id)
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .relative()
                                            .w(px(30.))
                                            .h(px(16.))
                                            .rounded_full()
                                            .bg(if aa_on {
                                                pal.accent_primary
                                            } else {
                                                pal.track
                                            })
                                            .child(
                                                div()
                                                    .absolute()
                                                    .top(px(2.))
                                                    .size(px(12.))
                                                    .rounded_full()
                                                    .bg(rgb(0xFFFFFF))
                                                    .with_spring(
                                                        thumb_id,
                                                        SpringAnimation::new(motion::SNAPPY).to(
                                                            if aa_on { 16.0f32 } else { 2.0f32 },
                                                        ),
                                                        |el, x| el.left(px(x)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_secondary)
                                            .child("Auto-accept"),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        match &this.handle {
                                            Some(h) => {
                                                let _ = h.set_auto_accept(&aa_target, !aa_on);
                                            }
                                            None => {
                                                this.show_toast("Starting…", ToastKind::Warning, cx)
                                            }
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        secondary_btn(text_id, pal)
                                            .px_2()
                                            .py(px(2.))
                                            .text_xs()
                                            .child("Text")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_text_composer_for(
                                                    Some(text_target_id.clone()),
                                                    String::new(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(ip_id)
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(2.))
                                            .rounded_md()
                                            .bg(if has_custom_opts {
                                                pal.accent_soft
                                            } else {
                                                pal.bg_elevated
                                            })
                                            .border_1()
                                            .border_color(if has_custom_opts {
                                                pal.accent_primary
                                            } else {
                                                pal.border_subtle
                                            })
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if has_custom_opts {
                                                pal.accent_cyan
                                            } else {
                                                pal.text_secondary
                                            })
                                            .child("Options")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.manual_ip_target_id = Some(ip_target_id.clone());
                                                this.manual_ip_target_name = ip_target_name.clone();
                                                this.manual_ip_draft = ip_current.clone();
                                                this.manual_ip_error = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(forget_id)
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(2.))
                                            .rounded_md()
                                            .bg(if confirming_forget {
                                                pal.status_danger
                                            } else {
                                                pal.status_danger_soft
                                            })
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if confirming_forget {
                                                rgb(0xFFFFFF)
                                            } else {
                                                pal.status_danger
                                            })
                                            .child(if confirming_forget {
                                                "Confirm?"
                                            } else {
                                                "Forget"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if confirming_forget {
                                                    if let Some(h) = &this.handle {
                                                        h.remove_trusted(&forget_target);
                                                    }
                                                    this.forget_confirm_id = None;
                                                } else {
                                                    this.forget_confirm_id = Some(forget_target.clone());
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    ),
            );
        }

        // First-class Nearby on Wi-Fi cards (zero pairing required).
        if !nearby.is_empty() {
            let mut nsec = div()
                .pt_2()
                .when(!self.state.trusted.is_empty(), |el| {
                    el.border_t_1().border_color(pal.border_subtle)
                })
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text_muted)
                        .child("Nearby on Wi-Fi (No pairing needed)"),
                );
            for (i, peer) in nearby.into_iter().enumerate() {
                let target_id = peer.device_id.clone();
                let drop_target_id = peer.device_id.clone();
                let text_target_id = peer.device_id.clone();
                let card_id = gpui::ElementId::Name(format!("nearby-card-{i}").into());
                let send_id = gpui::ElementId::Name(format!("nearby-send-{i}").into());
                let text_id = gpui::ElementId::Name(format!("nearby-text-{i}").into());
                let pair_id = gpui::ElementId::Name(format!("nearby-pair-{i}").into());
                let send_btn = if queue_nonempty {
                    primary_btn(send_id, pal)
                        .px_3()
                        .py(px(5.))
                        .text_xs()
                        .child("Send")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send_queued_items_to(target_id.clone(), cx);
                        }))
                } else {
                    primary_btn(send_id, pal)
                        .px_2p5()
                        .py(px(5.))
                        .text_xs()
                        .child("Pick & Send")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_files_async(Some(target_id.clone()), cx);
                        }))
                };
                nsec = nsec.child(
                    div()
                        .id(card_id)
                        .rounded_xl()
                        .bg(pal.bg_subtle)
                        .border_1()
                        .border_color(pal.border_subtle)
                        .drag_over::<ExternalPaths>(move |s, _, _, _| {
                            s.border_color(pal.accent_primary).bg(pal.accent_soft)
                        })
                        .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                            this.send_paths_to(
                                drop_target_id.clone(),
                                paths.0.iter().cloned().collect(),
                                cx,
                            );
                        }))
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2p5()
                                .child(
                                    div()
                                        .relative()
                                        .size(px(36.))
                                        .rounded_xl()
                                        .bg(pal.bg_elevated)
                                        .border_1()
                                        .border_color(pal.border_subtle)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .flex_none()
                                        .child(
                                            svg()
                                                .data(infer_device_icon(&peer.name))
                                                .size(px(16.))
                                                .text_color(pal.accent_primary),
                                        )
                                        .child(
                                            div()
                                                .absolute()
                                                .bottom(px(-2.))
                                                .right(px(-2.))
                                                .size(px(11.))
                                                .rounded_full()
                                                .border_2()
                                                .border_color(pal.bg_surface_solid)
                                                .bg(pal.status_online),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(pal.text_primary)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(peer.name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(pal.status_online)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(format!(
                                                    "Nearby · {} · Drop files",
                                                    peer.addr.ip()
                                                )),
                                        ),
                                )
                                .child(send_btn),
                        )
                        .child(
                            div()
                                .pt_2()
                                .border_t_1()
                                .border_color(pal.border_subtle)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(pal.text_muted)
                                        .child("No pairing required"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            secondary_btn(text_id, pal)
                                                .px_2()
                                                .py(px(2.))
                                                .text_xs()
                                                .child("Text")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_text_composer_for(
                                                        Some(text_target_id.clone()),
                                                        String::new(),
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(
                                            secondary_btn(pair_id, pal)
                                                .px_2()
                                                .py(px(2.))
                                                .text_xs()
                                                .child("Pair QR")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(h) = &this.handle {
                                                        this.state.qr = Some(h.pairing_qr());
                                                    }
                                                    this.qr_open = true;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        ),
                );
            }
            col = col.child(nsec);
        }

        card(pal).flex_1().min_h_0().flex().flex_col().child(
            div()
                .id("devices-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(col),
        )
    }

    fn web_drop_modal(&mut self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let info = self.state.web_drop.clone();
        let url_text = info
            .as_ref()
            .map(|w| w.url.clone())
            .unwrap_or_else(|| "Not running".to_string());
        let url_to_copy = info.as_ref().map(|w| w.url.clone());
        let active_pin = info.as_ref().and_then(|w| w.pin.clone());
        let timeout_label = match self.web_drop_idle_secs {
            300 => "5 min",
            900 => "15 min",
            3600 => "1 hour",
            _ => "No timeout",
        };
        let summary = match &info {
            Some(w) if w.files_count > 0 => format!(
                "Sharing {} file(s) ({}) · {}",
                w.files_count,
                fmt_bytes(w.total_bytes),
                if w.one_time {
                    "One-time link"
                } else {
                    timeout_label
                }
            ),
            Some(_) => format!("Receive-only session · {timeout_label}"),
            None => "Start a temporary LAN link for any browser.".to_string(),
        };
        let queue_len = self.state.queue.len();
        let allow_upload = self.web_drop_allow_upload;
        let allow_preview = self.web_drop_allow_preview;
        let one_time = self.web_drop_one_time;
        let pin_on = self.web_drop_pin_enabled;
        let pin_display = if self.web_drop_pin_code.len() == 4 {
            self.web_drop_pin_code.clone()
        } else {
            "----".to_string()
        };
        let note_display = if self.web_drop_note_draft.is_empty() {
            "Type a note or link for guests…".to_string()
        } else {
            format!("{}|", self.web_drop_note_draft)
        };
        let note_empty = self.web_drop_note_draft.is_empty();

        let wd_toggle = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .w_full()
                .cursor_pointer()
                .rounded_xl()
                .border_1()
                .border_color(pal.border_subtle)
                .bg(pal.bg_subtle)
                .px_3()
                .py_1p5()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text_primary)
                        .child(label),
                )
                .child(
                    div()
                        .relative()
                        .w(px(32.))
                        .h(px(18.))
                        .rounded_full()
                        .bg(if on { pal.accent_primary } else { pal.track })
                        .child(
                            div()
                                .absolute()
                                .top(px(2.))
                                .left(px(if on { 16. } else { 2. }))
                                .size(px(14.))
                                .rounded_full()
                                .bg(rgb(0xFFFFFF)),
                        ),
                )
        };

        div()
            .id("web-drop-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .px_4()
            .py_6()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.web_drop_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .occlude()
                    .w(px(400.))
                    .max_h_full()
                    .overflow_hidden()
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .shadow_lg()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child("Guest Web Drop"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_muted)
                                            .child("Share via browser with no app install"),
                                    ),
                            )
                            .child(
                                secondary_btn("wd-close", pal)
                                    .px_2()
                                    .py(px(4.))
                                    .child(
                                        svg()
                                            .data(icons::ICON_X)
                                            .size(px(13.))
                                            .text_color(pal.text_primary),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.web_drop_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("wd-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .pr_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .relative()
                                    .p_2p5()
                                    .rounded_2xl()
                                    .bg(rgb(0xFFFFFF))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(match &self.web_drop_qr_image {
                                        Some(im) if info.is_some() => {
                                            img(im.clone()).size(px(148.)).into_any_element()
                                        }
                                        _ => div()
                                            .size(px(148.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .text_color(rgb(0x475569))
                                            .child("Starting Web Drop…")
                                            .into_any_element(),
                                    })
                                    .child(
                                        div()
                                            .absolute()
                                            .size(px(30.))
                                            .rounded_lg()
                                            .bg(rgb(0xFFFFFF))
                                            .p_1()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                img(self.brand_image.clone())
                                                    .size(px(22.))
                                                    .rounded(px(5.)),
                                            ),
                                    ),
                            )
                            .when_some(active_pin, |el, p| {
                                el.child(
                                    div()
                                        .px_3()
                                        .py_1()
                                        .rounded_full()
                                        .bg(pal.accent_soft)
                                        .border_1()
                                        .border_color(pal.accent_primary)
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.accent_cyan)
                                        .child(format!("Session PIN: {p}")),
                                )
                            })
                            .child(
                                div()
                                    .w_full()
                                    .rounded_xl()
                                    .border_1()
                                    .border_color(pal.border_subtle)
                                    .bg(pal.bg_subtle)
                                    .px_3()
                                    .py_2()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_primary)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(url_text),
                                    )
                                    .child(
                                        div().text_xs().text_color(pal.text_muted).child(summary),
                                    ),
                            )
                            .when(info.is_some(), |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .rounded_lg()
                                                .border_1()
                                                .border_color(pal.border_subtle)
                                                .bg(pal.bg_subtle)
                                                .px_2p5()
                                                .py_1p5()
                                                .text_xs()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_color(if note_empty {
                                                    pal.text_muted
                                                } else {
                                                    pal.text_primary
                                                })
                                                .child(note_display),
                                        )
                                        .child(
                                            primary_btn("wd-note-send", pal)
                                                .px_2p5()
                                                .py_1p5()
                                                .text_xs()
                                                .child("Push")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.push_web_drop_note(cx);
                                                })),
                                        ),
                                )
                            })
                            .child(
                                wd_toggle("wd-allow-upload", "Allow guest uploads & text", allow_upload)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.web_drop_allow_upload = !this.web_drop_allow_upload;
                                        this.start_or_restart_web_drop(cx);
                                    })),
                            )
                            .child(
                                wd_toggle("wd-allow-preview", "Allow media preview & streaming", allow_preview)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.web_drop_allow_preview = !this.web_drop_allow_preview;
                                        this.start_or_restart_web_drop(cx);
                                    })),
                            )
                            .child(
                                wd_toggle("wd-one-time", "One-time burn after download", one_time)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.web_drop_one_time = !this.web_drop_one_time;
                                        this.start_or_restart_web_drop(cx);
                                    })),
                            )
                            .child(
                                wd_toggle(
                                    "wd-pin-toggle",
                                    if pin_on {
                                        "Require 4-digit PIN (active)"
                                    } else {
                                        "Require 4-digit PIN"
                                    },
                                    pin_on,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.web_drop_pin_enabled = !this.web_drop_pin_enabled;
                                    if this.web_drop_pin_enabled {
                                        this.web_drop_pin_code = generate_random_pin();
                                    }
                                    this.start_or_restart_web_drop(cx);
                                })),
                            )
                            .when(pin_on, |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .px_2()
                                        .text_xs()
                                        .text_color(pal.text_muted)
                                        .child(format!("Current PIN: {pin_display}"))
                                        .child(
                                            div()
                                                .id("wd-pin-regen")
                                                .cursor_pointer()
                                                .text_color(pal.accent_cyan)
                                                .child("New PIN")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.web_drop_pin_code = generate_random_pin();
                                                    this.start_or_restart_web_drop(cx);
                                                })),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("wd-timeout-cycle")
                                    .w_full()
                                    .cursor_pointer()
                                    .rounded_xl()
                                    .border_1()
                                    .border_color(pal.border_subtle)
                                    .bg(pal.bg_subtle)
                                    .px_3()
                                    .py_1p5()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.text_primary)
                                            .child("Idle timeout"),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py(px(2.))
                                            .rounded_full()
                                            .bg(pal.accent_soft)
                                            .text_xs()
                                            .text_color(pal.accent_cyan)
                                            .child(timeout_label),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.web_drop_idle_secs = match this.web_drop_idle_secs {
                                            300 => 900,
                                            900 => 3600,
                                            3600 => 0,
                                            _ => 300,
                                        };
                                        this.start_or_restart_web_drop(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                secondary_btn("wd-copy", pal)
                                    .flex_1()
                                    .justify_center()
                                    .text_xs()
                                    .child(
                                        svg()
                                            .data(icons::ICON_COPY)
                                            .size(px(13.))
                                            .text_color(pal.text_primary),
                                    )
                                    .child("Copy link")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(u) = &url_to_copy {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                u.clone(),
                                            ));
                                            this.show_toast(
                                                "Copied Guest Web Drop link",
                                                ToastKind::Success,
                                                cx,
                                            );
                                        }
                                    })),
                            )
                            .child(
                                secondary_btn("wd-refresh", pal)
                                    .flex_1()
                                    .justify_center()
                                    .text_xs()
                                    .child(if queue_len > 0 {
                                        format!("Sync queue ({queue_len})")
                                    } else {
                                        "Restart link".to_string()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_or_restart_web_drop(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                div()
                                    .id("wd-stop")
                                    .flex_1()
                                    .cursor_pointer()
                                    .rounded_lg()
                                    .bg(pal.status_danger_soft)
                                    .px_3()
                                    .py(px(6.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.status_danger)
                                    .child("Stop sharing")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(h) = &this.handle {
                                            h.stop_web_drop();
                                        }
                                        this.state.web_drop = None;
                                        this.web_drop_open = false;
                                        this.sync_tray();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                primary_btn("wd-hide", pal)
                                    .flex_1()
                                    .justify_center()
                                    .text_xs()
                                    .child("Hide")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.web_drop_open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }

    fn qr_popover(&mut self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let addr_text = self
            .state
            .qr
            .as_ref()
            .map(|q| q.addr.to_string())
            .unwrap_or_else(|| "Preparing…".to_string());
        let uri_to_copy = self.state.qr.as_ref().map(|q| q.uri.clone());
        let tab = self.qr_tab;
        let parsed_preview = if tab == 1 && !self.pair_uri_draft.trim().is_empty() {
            PairingQr::parse(self.pair_uri_draft.trim()).ok()
        } else {
            None
        };
        let draft_display = if self.pair_uri_draft.is_empty() {
            "aerodrop://pair?...".to_string()
        } else {
            let truncated: String = self.pair_uri_draft.chars().take(64).collect();
            if self.pair_uri_draft.chars().count() > 64 {
                format!("{truncated}…|")
            } else {
                format!("{truncated}|")
            }
        };

        div()
            .id("qr-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.qr_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .occlude()
                    .w(px(360.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .shadow_lg()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child("Pair a device"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_muted)
                                            .child(if tab == 0 {
                                                "Scan with aerodrop on your phone"
                                            } else {
                                                "Paste another device's aerodrop:// URI"
                                            }),
                                    ),
                            )
                            .child(
                                secondary_btn("qr-close", pal)
                                    .px_2()
                                    .py(px(4.))
                                    .child(
                                        svg()
                                            .data(icons::ICON_X)
                                            .size(px(13.))
                                            .text_color(pal.text_primary),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.qr_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .gap_1p5()
                            .p_1()
                            .rounded_xl()
                            .bg(pal.bg_subtle)
                            .border_1()
                            .border_color(pal.border_subtle)
                            .child(
                                div()
                                    .id("qr-tab-show")
                                    .flex_1()
                                    .cursor_pointer()
                                    .py_1()
                                    .rounded_lg()
                                    .bg(if tab == 0 {
                                        pal.accent_primary
                                    } else {
                                        pal.bg_subtle
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if tab == 0 {
                                        rgb(0xFFFFFF).into()
                                    } else {
                                        pal.text_secondary
                                    })
                                    .child("Show my QR")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.qr_tab = 0;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("qr-tab-uri")
                                    .flex_1()
                                    .cursor_pointer()
                                    .py_1()
                                    .rounded_lg()
                                    .bg(if tab == 1 {
                                        pal.accent_primary
                                    } else {
                                        pal.bg_subtle
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if tab == 1 {
                                        rgb(0xFFFFFF).into()
                                    } else {
                                        pal.text_secondary
                                    })
                                    .child("Pair with URI")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.qr_tab = 1;
                                        this.pair_uri_error = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when(tab == 0, |el| {
                        el.child(
                            div()
                                .relative()
                                .p_3()
                                .rounded_2xl()
                                .bg(rgb(0xFFFFFF))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(match &self.qr_image {
                                    Some(im) => img(im.clone()).size(px(176.)).into_any_element(),
                                    None => div()
                                        .size(px(176.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(rgb(0x475569))
                                        .child("QR unavailable")
                                        .into_any_element(),
                                })
                                .child(
                                    div()
                                        .absolute()
                                        .size(px(34.))
                                        .rounded_lg()
                                        .bg(rgb(0xFFFFFF))
                                        .p_1()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            img(self.brand_image.clone())
                                                .size(px(26.))
                                                .rounded(px(6.)),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .rounded_xl()
                                .border_1()
                                .border_color(pal.border_subtle)
                                .bg(pal.bg_subtle)
                                .px_3()
                                .py_2()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .text_xs()
                                .child(div().text_color(pal.text_secondary).child(addr_text))
                                .child(div().text_color(pal.status_online).child("TLS pinned")),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .child(
                                    secondary_btn("qr-copy", pal)
                                        .flex_1()
                                        .justify_center()
                                        .text_xs()
                                        .child(
                                            svg()
                                                .data(icons::ICON_COPY)
                                                .size(px(13.))
                                                .text_color(pal.text_primary),
                                        )
                                        .child("Copy URI")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(uri) = &uri_to_copy {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    uri.clone(),
                                                ));
                                                this.show_toast(
                                                    "Copied pairing URI",
                                                    ToastKind::Success,
                                                    cx,
                                                );
                                            }
                                        })),
                                )
                                .child(
                                    primary_btn("qr-refresh", pal)
                                        .flex_1()
                                        .justify_center()
                                        .text_xs()
                                        .child(
                                            svg()
                                                .data(icons::ICON_REFRESH)
                                                .size(px(13.))
                                                .text_color(rgb(0xFFFFFF)),
                                        )
                                        .child("New code")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            match &this.handle {
                                                Some(h) => {
                                                    let info = h.refresh_pair_token();
                                                    this.state.qr = Some(info);
                                                    this.show_toast(
                                                        "Pair token rotated",
                                                        ToastKind::Info,
                                                        cx,
                                                    );
                                                }
                                                None => this.show_toast(
                                                    "Starting…",
                                                    ToastKind::Warning,
                                                    cx,
                                                ),
                                            }
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when(tab == 1, |el| {
                        el.child(
                            div()
                                .w_full()
                                .rounded_xl()
                                .border_1()
                                .border_color(if self.pair_uri_error.is_some() {
                                    pal.status_danger
                                } else {
                                    pal.accent_primary
                                })
                                .bg(pal.bg_subtle)
                                .px_3()
                                .py_2p5()
                                .text_xs()
                                .overflow_hidden()
                                .text_color(if self.pair_uri_draft.is_empty() {
                                    pal.text_muted
                                } else {
                                    pal.text_primary
                                })
                                .child(draft_display),
                        )
                        .when_some(parsed_preview, |el, p| {
                            let short_fp = hex::encode(&p.fp[..4]);
                            el.child(
                                div()
                                    .w_full()
                                    .rounded_xl()
                                    .bg(pal.status_online_soft)
                                    .border_1()
                                    .border_color(pal.border_subtle)
                                    .px_3()
                                    .py_2()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .text_xs()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child(p.name),
                                    )
                                    .child(
                                        div()
                                            .text_color(pal.status_online)
                                            .child(format!("{}:{} · fp {short_fp}…", p.ip, p.port)),
                                    ),
                            )
                        })
                        .when_some(self.pair_uri_error.clone(), |el, err| {
                            el.child(
                                div()
                                    .w_full()
                                    .text_xs()
                                    .text_color(pal.status_danger)
                                    .child(err),
                            )
                        })
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .child(
                                    secondary_btn("qr-uri-paste", pal)
                                        .flex_1()
                                        .justify_center()
                                        .text_xs()
                                        .child("Paste")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(item) = cx.read_from_clipboard() {
                                                if let Some(text) = item.text() {
                                                    this.pair_uri_draft = text.trim().to_string();
                                                    this.pair_uri_error = None;
                                                }
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    primary_btn("qr-uri-submit", pal)
                                        .flex_1()
                                        .justify_center()
                                        .text_xs()
                                        .child("Pair device")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_pair_uri(cx);
                                        })),
                                ),
                        )
                    }),
            )
    }

    fn rename_modal(&self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let draft_len = self.rename_draft.chars().count();
        let draft_display = if self.rename_draft.is_empty() {
            "Type a device name…".to_string()
        } else {
            format!("{}|", self.rename_draft)
        };
        let default_name = self.default_device_name.clone();
        div()
            .id("rename-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.rename_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .occlude()
                    .w(px(380.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child("Rename this device"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child("Broadcast instantly over LAN & synced to paired devices."),
                            ),
                    )
                    .child(
                        div()
                            .rounded_xl()
                            .border_1()
                            .border_color(if self.rename_error.is_some() {
                                pal.status_danger
                            } else {
                                pal.accent_primary
                            })
                            .bg(pal.bg_subtle)
                            .px_3()
                            .py_2p5()
                            .text_sm()
                            .text_color(if self.rename_draft.is_empty() {
                                pal.text_muted
                            } else {
                                pal.text_primary
                            })
                            .child(draft_display),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(
                                div()
                                    .text_color(pal.status_danger)
                                    .child(self.rename_error.clone().unwrap_or_default()),
                            )
                            .child(
                                div()
                                    .text_color(pal.text_muted)
                                    .child(format!("{draft_len} / 48")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                secondary_btn("rename-reset", pal)
                                    .px_2p5()
                                    .py(px(5.))
                                    .text_xs()
                                    .child("Reset default")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.rename_draft = default_name.clone();
                                        this.rename_error = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2()
                                    .child(
                                        secondary_btn("rename-cancel", pal)
                                            .px_3()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.rename_open = false;
                                                this.rename_error = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        primary_btn("rename-save", pal)
                                            .px_3p5()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Save")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_device_name(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    fn manual_ip_modal(&self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let draft_display = if self.manual_ip_draft.is_empty() {
            "100.64.0.5 or 192.168.1.42:47820".to_string()
        } else {
            format!("{}|", self.manual_ip_draft)
        };
        let target_id = self.manual_ip_target_id.clone().unwrap_or_default();
        let dev_opt = self
            .state
            .trusted
            .iter()
            .find(|t| t.device_id == target_id)
            .cloned();
        let peer_name = self.manual_ip_target_name.clone();
        let custom_dir_label = dev_opt
            .as_ref()
            .and_then(|d| d.receive_dir.as_ref())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "Default receive folder".to_string());
        let has_custom_dir = dev_opt
            .as_ref()
            .is_some_and(|d| d.receive_dir.is_some());
        let auto_copy_on = dev_opt.as_ref().is_some_and(|d| d.auto_copy_text);
        let dir_pick_id = target_id.clone();
        let dir_reset_id = target_id.clone();
        let ac_id = target_id;

        div()
            .id("manual-ip-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.manual_ip_target_id = None;
                this.manual_ip_error = None;
                cx.notify();
            }))
            .child(
                div()
                    .occlude()
                    .w(px(440.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child(format!("Options for {peer_name}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child("Manual VPN/subnet IP, custom receive folder, and clipboard behavior."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text_secondary)
                                    .child("Manual address (IP:port)"),
                            )
                            .child(
                                div()
                                    .rounded_xl()
                                    .border_1()
                                    .border_color(if self.manual_ip_error.is_some() {
                                        pal.status_danger
                                    } else {
                                        pal.accent_primary
                                    })
                                    .bg(pal.bg_subtle)
                                    .px_3()
                                    .py_2()
                                    .text_sm()
                                    .text_color(if self.manual_ip_draft.is_empty() {
                                        pal.text_muted
                                    } else {
                                        pal.text_primary
                                    })
                                    .child(draft_display),
                            ),
                    )
                    .when_some(self.manual_ip_error.clone(), |el, err| {
                        el.child(div().text_xs().text_color(pal.status_danger).child(err))
                    })
                    .child(
                        div()
                            .w_full()
                            .rounded_xl()
                            .border_1()
                            .border_color(pal.border_subtle)
                            .bg(pal.bg_subtle)
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.text_primary)
                                            .child("Custom receive folder"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_muted)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(custom_dir_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_1p5()
                                    .flex_none()
                                    .when(has_custom_dir, |el| {
                                        el.child(
                                            secondary_btn("dev-dir-reset", pal)
                                                .px_2()
                                                .py(px(3.))
                                                .text_xs()
                                                .child("Reset")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(h) = &this.handle {
                                                        let _ = h.set_peer_receive_dir(
                                                            &dir_reset_id,
                                                            None,
                                                        );
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                    })
                                    .child(
                                        secondary_btn("dev-dir-choose", pal)
                                            .px_2p5()
                                            .py(px(3.))
                                            .text_xs()
                                            .child("Choose")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.pick_peer_receive_dir_async(
                                                    dir_pick_id.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("dev-auto-copy-text")
                            .w_full()
                            .cursor_pointer()
                            .rounded_xl()
                            .border_1()
                            .border_color(pal.border_subtle)
                            .bg(pal.bg_subtle)
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.text_primary)
                                            .child("Auto-copy received text"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_muted)
                                            .child("Skips private keys and sensitive secrets."),
                                    ),
                            )
                            .child(
                                div()
                                    .px_2p5()
                                    .py(px(3.))
                                    .rounded_full()
                                    .bg(if auto_copy_on {
                                        pal.status_online_soft
                                    } else {
                                        pal.track
                                    })
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if auto_copy_on {
                                        pal.status_online
                                    } else {
                                        pal.text_muted
                                    })
                                    .child(if auto_copy_on { "On" } else { "Off" }),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(h) = &this.handle {
                                    let _ = h.set_peer_auto_copy_text(&ac_id, !auto_copy_on);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                secondary_btn("manual-ip-clear", pal)
                                    .px_2p5()
                                    .py(px(5.))
                                    .text_xs()
                                    .child("Clear IP")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.manual_ip_draft.clear();
                                        this.manual_ip_error = None;
                                        this.save_manual_ip(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2()
                                    .child(
                                        secondary_btn("manual-ip-cancel", pal)
                                            .px_3()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Close")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.manual_ip_target_id = None;
                                                this.manual_ip_error = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        primary_btn("manual-ip-save", pal)
                                            .px_3p5()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Save IP")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_manual_ip(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    fn settings_modal(&self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let toggle_switch = |on: bool, enabled: bool| -> Div {
            let track_bg = if !enabled {
                pal.track
            } else if on {
                pal.status_online
            } else {
                pal.border_strong
            };
            let knob_bg = if enabled {
                rgb(0xFFFFFF)
            } else {
                pal.text_muted
            };
            div()
                .flex_none()
                .w(px(34.))
                .h(px(19.))
                .rounded_full()
                .bg(track_bg)
                .p(px(2.))
                .flex()
                .flex_row()
                .items_center()
                .when(on && enabled, |el| el.justify_end())
                .when(!(on && enabled), |el| el.justify_start())
                .child(div().size(px(15.)).rounded_full().bg(knob_bg))
        };

        let section_label = |text: &'static str| -> Div {
            div()
                .px_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_muted)
                .child(text)
        };

        let settings_group = || -> Div {
            div()
                .w_full()
                .rounded_xl()
                .border_1()
                .border_color(pal.border_subtle)
                .bg(pal.bg_subtle)
                .overflow_hidden()
                .flex()
                .flex_col()
        };

        let divider = || -> Div {
            div().h(px(1.)).w_full().bg(pal.border_subtle)
        };

        let toggle_row = |id: &'static str,
                          title: &'static str,
                          subtitle: &'static str,
                          on: bool,
                          enabled: bool| {
            div()
                .id(id)
                .w_full()
                .px_3p5()
                .py_2p5()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .when(enabled, |el| {
                    el.cursor_pointer().hover(move |s| s.bg(pal.bg_hover))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if enabled {
                                    pal.text_primary
                                } else {
                                    pal.text_muted
                                })
                                .child(title),
                        )
                        .child(div().text_xs().text_color(pal.text_muted).child(subtitle)),
                )
                .child(toggle_switch(on, enabled))
        };

        let segmented_btn = |id: &'static str,
                             label: &'static str,
                             icon_data: Option<&'static [u8]>,
                             selected: bool| {
            let fg = if selected {
                rgb(0xFFFFFF)
            } else {
                pal.text_secondary
            };
            let mut btn = div()
                .id(id)
                .cursor_pointer()
                .whitespace_nowrap()
                .px_2p5()
                .py(px(4.))
                .rounded_md()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .bg(if selected {
                    pal.accent_primary
                } else {
                    gpui::rgba(0x00000000)
                });
            if !selected {
                btn = btn.hover(move |s| s.bg(pal.bg_hover));
            }
            if let Some(icon) = icon_data {
                btn = btn.child(svg().data(icon).size(px(12.)).text_color(fg));
            }
            btn.child(label)
        };

        let tab = self.settings_tab;
        let has_update_available = matches!(self.update_state, UpdateUiState::Available(_));
        let update_available_ver = match &self.update_state {
            UpdateUiState::Available(info) => Some(info.version.clone()),
            _ => None,
        };

        // Left navigation rail
        let mut nav_items = div().flex().flex_col().gap_1();
        for item in SettingsTab::ALL {
            let active = item == tab;
            let show_dot = item == SettingsTab::About && has_update_available;
            let fg = if active {
                pal.accent_cyan
            } else {
                pal.text_secondary
            };
            let mut row = div()
                .id(gpui::ElementId::Name(
                    format!("set-tab-{}", item.label().to_ascii_lowercase()).into(),
                ))
                .cursor_pointer()
                .w_full()
                .px_2p5()
                .py(px(7.))
                .rounded_lg()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .bg(if active {
                    pal.accent_soft
                } else {
                    gpui::rgba(0x00000000)
                })
                .border_1()
                .border_color(if active {
                    pal.accent_primary
                } else {
                    gpui::rgba(0x00000000)
                });
            if !active {
                row = row.hover(move |s| s.bg(pal.bg_hover));
            }
            row = row
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(svg().data(item.icon()).size(px(14.)).text_color(fg))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if active {
                                    pal.text_primary
                                } else {
                                    pal.text_secondary
                                })
                                .child(item.label()),
                        ),
                )
                .when(show_dot, |el| {
                    el.child(div().size(px(7.)).rounded_full().bg(pal.accent_cyan))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_tab = item;
                    if item == SettingsTab::Network {
                        this.settings_net_interfaces = list_network_interfaces();
                    } else if item == SettingsTab::Transfers {
                        this.settings_downloads_free_bytes = available_disk_space(&this.downloads);
                    }
                    cx.notify();
                }));
            nav_items = nav_items.child(row);
        }

        let nav_rail = div()
            .w(px(172.))
            .flex_none()
            .h_full()
            .bg(pal.bg_subtle)
            .border_r_1()
            .border_color(pal.border_subtle)
            .p_3()
            .flex()
            .flex_col()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .px_1()
                            .pt_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        svg()
                                            .data(icons::ICON_SETTINGS)
                                            .size(px(14.))
                                            .text_color(pal.accent_cyan),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child("Settings"),
                                    ),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded_full()
                                    .bg(pal.track)
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                            ),
                    )
                    .child(nav_items),
            )
            .child(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child("Ctrl+, · Esc to close"),
            );

        // Right pane content
        let mut content = div().w_full().flex().flex_col().gap_3();

        match tab {
            SettingsTab::General => {
                let listen_label = self
                    .state
                    .listening
                    .map(|a| format!("Listening on {a}"))
                    .unwrap_or_else(|| "Starting service...".to_string());
                let tray_available = self.tray.is_some();
                let tray_sub = if tray_available {
                    "Keep receiving files in the background after closing the window."
                } else {
                    "System tray is unavailable on this desktop session."
                };

                let theme_picker = div()
                    .flex_none()
                    .p(px(3.))
                    .rounded_lg()
                    .border_1()
                    .border_color(pal.border_subtle)
                    .bg(pal.bg_canvas)
                    .flex()
                    .flex_row()
                    .gap_0p5()
                    .child(
                        segmented_btn(
                            "set-theme-system",
                            "Auto",
                            Some(icons::ICON_MONITOR),
                            self.prefs.theme == ThemeMode::System,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_theme_explicit(ThemeMode::System, cx);
                        })),
                    )
                    .child(
                        segmented_btn(
                            "set-theme-dark",
                            "Dark",
                            Some(icons::ICON_MOON),
                            self.prefs.theme == ThemeMode::Dark,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_theme_explicit(ThemeMode::Dark, cx);
                        })),
                    )
                    .child(
                        segmented_btn(
                            "set-theme-light",
                            "Light",
                            Some(icons::ICON_SUN),
                            self.prefs.theme == ThemeMode::Light,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_theme_explicit(ThemeMode::Light, cx);
                        })),
                    );

                content = content
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Device & appearance"))
                            .child(
                                settings_group()
                                    .child(
                                        div()
                                            .px_3p5()
                                            .py_2p5()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(pal.text_primary)
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .child(self.device_name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(pal.text_muted)
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .child(listen_label),
                                                    ),
                                            )
                                            .child(
                                                secondary_btn("set-open-rename", pal)
                                                    .flex_none()
                                                    .px_2p5()
                                                    .py(px(4.))
                                                    .text_xs()
                                                    .child("Rename")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.settings_open = false;
                                                        this.rename_draft = this.device_name.clone();
                                                        this.rename_error = None;
                                                        this.rename_open = true;
                                                        this.focus_handle.focus(window, cx);
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .child(divider())
                                    .child(
                                        div()
                                            .px_3p5()
                                            .py_2p5()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(pal.text_primary)
                                                            .child("Theme"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(pal.text_muted)
                                                            .child("Match OS or lock a dark or light palette."),
                                                    ),
                                            )
                                            .child(theme_picker),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Behavior & desktop integration"))
                            .child(
                                settings_group()
                                    .child(
                                        toggle_row(
                                            "set-dnd",
                                            "Do Not Disturb",
                                            "Mute incoming file and text offers without closing aerodrop.",
                                            self.state.dnd,
                                            true,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_dnd(cx);
                                        })),
                                    )
                                    .child(divider())
                                    .child(
                                        toggle_row(
                                            "set-close-tray",
                                            "Close hides to system tray",
                                            tray_sub,
                                            self.prefs.close_to_tray && tray_available,
                                            tray_available,
                                        )
                                        .when(tray_available, |el| {
                                            el.on_click(cx.listener(|this, _, _, cx| {
                                                this.prefs.close_to_tray =
                                                    !this.prefs.close_to_tray;
                                                this.prefs.save(&this.config_dir);
                                                cx.notify();
                                            }))
                                        }),
                                    )
                                    .child(divider())
                                    .child(
                                        toggle_row(
                                            "set-notifications",
                                            "Desktop notifications",
                                            "Show alerts for incoming offers and completed transfers when unfocused.",
                                            self.prefs.desktop_notifications,
                                            true,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.prefs.desktop_notifications =
                                                !this.prefs.desktop_notifications;
                                            this.prefs.save(&this.config_dir);
                                            cx.notify();
                                        })),
                                    )
                                    .child(divider())
                                    .child(
                                        toggle_row(
                                            "set-autostart",
                                            "Start at login",
                                            "Launch minimized to the system tray when you sign in.",
                                            self.autostart_enabled,
                                            true,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let target = !this.autostart_enabled;
                                            match os_integration::set_autostart_enabled(target) {
                                                Ok(()) => {
                                                    this.autostart_enabled = target;
                                                    this.show_toast(
                                                        if target {
                                                            "Start at login enabled"
                                                        } else {
                                                            "Start at login disabled"
                                                        },
                                                        ToastKind::Success,
                                                        cx,
                                                    );
                                                }
                                                Err(e) => {
                                                    this.show_toast(
                                                        format!(
                                                            "Could not update startup setting: {e}"
                                                        ),
                                                        ToastKind::Error,
                                                        cx,
                                                    );
                                                }
                                            }
                                            cx.notify();
                                        })),
                                    )
                                    .child(divider())
                                    .child(
                                        toggle_row(
                                            "set-context-menu",
                                            "Right-click \"Send with aerodrop\"",
                                            "Add a file manager context menu entry for quick sending.",
                                            self.context_menu_enabled,
                                            true,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let target = !this.context_menu_enabled;
                                            match os_integration::set_context_menu_enabled(target) {
                                                Ok(()) => {
                                                    this.context_menu_enabled = target;
                                                    this.show_toast(
                                                        if target {
                                                            "Right-click menu enabled"
                                                        } else {
                                                            "Right-click menu removed"
                                                        },
                                                        ToastKind::Success,
                                                        cx,
                                                    );
                                                }
                                                Err(e) => {
                                                    this.show_toast(
                                                        format!(
                                                            "Could not update context menu: {e}"
                                                        ),
                                                        ToastKind::Error,
                                                        cx,
                                                    );
                                                }
                                            }
                                            cx.notify();
                                        })),
                                    ),
                            ),
                    );
            }
            SettingsTab::Transfers => {
                let downloads_path = self.downloads.clone();
                let free_label = self
                    .settings_downloads_free_bytes
                    .map(|b| format!("{} available", fmt_bytes(b)));

                let visibility_picker = div()
                    .flex_none()
                    .p(px(3.))
                    .rounded_lg()
                    .border_1()
                    .border_color(pal.border_subtle)
                    .bg(pal.bg_canvas)
                    .flex()
                    .flex_row()
                    .gap_0p5()
                    .child(
                        segmented_btn(
                            "set-vis-everyone",
                            "Everyone",
                            None,
                            self.state.receive_mode == ReceiveMode::Everyone,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_receive_mode_explicit(ReceiveMode::Everyone, cx);
                        })),
                    )
                    .child(
                        segmented_btn(
                            "set-vis-10min",
                            "10 min",
                            None,
                            self.state.receive_mode == ReceiveMode::EveryoneTenMin,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_receive_mode_explicit(ReceiveMode::EveryoneTenMin, cx);
                        })),
                    )
                    .child(
                        segmented_btn(
                            "set-vis-paired",
                            "Paired only",
                            None,
                            self.state.receive_mode == ReceiveMode::PairedOnly,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_receive_mode_explicit(ReceiveMode::PairedOnly, cx);
                        })),
                    );

                let organize_picker = div()
                    .flex_none()
                    .p(px(3.))
                    .rounded_lg()
                    .border_1()
                    .border_color(pal.border_subtle)
                    .bg(pal.bg_canvas)
                    .flex()
                    .flex_row()
                    .gap_0p5()
                    .child(
                        segmented_btn(
                            "set-org-flat",
                            "Flat",
                            None,
                            self.prefs.organize_mode == OrganizeMode::Flat,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_organize_mode_explicit(OrganizeMode::Flat, cx);
                        })),
                    )
                    .child(
                        segmented_btn(
                            "set-org-device",
                            "By device",
                            None,
                            self.prefs.organize_mode == OrganizeMode::ByDevice,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_organize_mode_explicit(OrganizeMode::ByDevice, cx);
                        })),
                    )
                    .child(
                        segmented_btn(
                            "set-org-date",
                            "By date",
                            None,
                            self.prefs.organize_mode == OrganizeMode::ByDate,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_organize_mode_explicit(OrganizeMode::ByDate, cx);
                        })),
                    );

                content = content
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Nearby visibility"))
                            .child(
                                settings_group().child(
                                    div()
                                        .px_3p5()
                                        .py_3()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(pal.text_primary)
                                                        .child("Who can send to this PC"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(pal.text_muted)
                                                        .child("Unpaired transfers always ask before accepting."),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .child(visibility_picker),
                                        ),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Incoming files"))
                            .child(
                                settings_group()
                                    .child(
                                        div()
                                            .px_3p5()
                                            .py_3()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .gap_0p5()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(pal.text_primary)
                                                                    .child("Receive folder"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(pal.text_muted)
                                                                    .overflow_hidden()
                                                                    .whitespace_nowrap()
                                                                    .child(
                                                                        self.downloads
                                                                            .display()
                                                                            .to_string(),
                                                                    ),
                                                            )
                                                            .when_some(free_label, |el, lbl| {
                                                                el.child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(pal.accent_cyan)
                                                                        .child(lbl),
                                                                )
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        secondary_btn("set-dl-open", pal)
                                                            .px_2p5()
                                                            .py(px(4.))
                                                            .text_xs()
                                                            .child(
                                                                svg()
                                                                    .data(icons::ICON_FOLDER)
                                                                    .size(px(12.))
                                                                    .text_color(pal.text_primary),
                                                            )
                                                            .child("Open")
                                                            .on_click(cx.listener(
                                                                move |_, _, _, _| {
                                                                    open_folder(&downloads_path);
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        secondary_btn("set-dl-change", pal)
                                                            .px_2p5()
                                                            .py(px(4.))
                                                            .text_xs()
                                                            .child("Change")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.pick_downloads_dir_async(cx);
                                                                },
                                                            )),
                                                    )
                                                    .when(self.prefs.downloads_dir.is_some(), |el| {
                                                        el.child(
                                                            secondary_btn("set-dl-reset", pal)
                                                                .px_2p5()
                                                                .py(px(4.))
                                                                .text_xs()
                                                                .child("Reset")
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        let def = this
                                                                            .default_downloads
                                                                            .clone();
                                                                        this.downloads =
                                                                            def.clone();
                                                                        this.prefs.downloads_dir =
                                                                            None;
                                                                        this.prefs.save(
                                                                            &this.config_dir,
                                                                        );
                                                                        this.settings_downloads_free_bytes =
                                                                            available_disk_space(
                                                                                &def,
                                                                            );
                                                                        if let Some(h) =
                                                                            &this.handle
                                                                        {
                                                                            h.set_downloads_dir(def);
                                                                        }
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(divider())
                                    .child(
                                        div()
                                            .px_3p5()
                                            .py_3()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(pal.text_primary)
                                                            .child("Organize incoming files"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(pal.text_muted)
                                                            .child(format!(
                                                                "Example: {}",
                                                                organize_mode_example(
                                                                    self.prefs.organize_mode
                                                                )
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .child(organize_picker),
                                            ),
                                    ),
                            ),
                    );
            }
            SettingsTab::Network => {
                let saved_ip = self.prefs.advertise_ip.clone();
                let ifaces = self.settings_net_interfaces.clone();
                let saved_missing = saved_ip
                    .as_deref()
                    .map(|s| !ifaces.iter().any(|i| i.ip.to_string() == s))
                    .unwrap_or(false);

                let iface_row = |id: gpui::ElementId,
                                 title: String,
                                 subtitle: String,
                                 badge: Option<(&'static str, bool)>,
                                 selected: bool| {
                    div()
                        .id(id)
                        .cursor_pointer()
                        .w_full()
                        .px_3p5()
                        .py_2p5()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .bg(if selected {
                            pal.accent_soft
                        } else {
                            gpui::rgba(0x00000000)
                        })
                        .hover(move |s| {
                            if selected {
                                s.bg(pal.accent_soft)
                            } else {
                                s.bg(pal.bg_hover)
                            }
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(pal.text_primary)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(title),
                                        )
                                        .when_some(badge, |el, (label, is_warn)| {
                                            el.child(
                                                div()
                                                    .flex_none()
                                                    .px_1p5()
                                                    .py(px(1.))
                                                    .rounded_full()
                                                    .bg(if is_warn {
                                                        pal.status_warning_soft
                                                    } else {
                                                        pal.accent_soft
                                                    })
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if is_warn {
                                                        pal.status_warning
                                                    } else {
                                                        pal.accent_cyan
                                                    })
                                                    .child(label),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(pal.text_muted)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(subtitle),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .size(px(18.))
                                .rounded_full()
                                .border_1()
                                .border_color(if selected {
                                    pal.accent_primary
                                } else {
                                    pal.border_strong
                                })
                                .bg(if selected {
                                    pal.accent_primary
                                } else {
                                    gpui::rgba(0x00000000)
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(selected, |el| {
                                    el.child(
                                        svg()
                                            .data(icons::ICON_CHECK)
                                            .size(px(11.))
                                            .text_color(rgb(0xFFFFFF)),
                                    )
                                }),
                        )
                };

                let mut iface_list = settings_group().child(
                    iface_row(
                        gpui::ElementId::Name("set-iface-auto".into()),
                        "Auto (LAN)".to_string(),
                        "Automatically chooses your primary local Wi-Fi or Ethernet interface"
                            .to_string(),
                        None,
                        saved_ip.is_none(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_advertise_ip_explicit(None, cx);
                    })),
                );

                for (idx, iface) in ifaces.into_iter().enumerate() {
                    let ip_str = iface.ip.to_string();
                    let selected = saved_ip.as_deref() == Some(ip_str.as_str());
                    let badge = if iface.is_vpn {
                        Some(("VPN", false))
                    } else {
                        None
                    };
                    let ip_for_click = ip_str.clone();
                    iface_list = iface_list.child(divider()).child(
                        iface_row(
                            gpui::ElementId::Name(format!("set-iface-{idx}").into()),
                            iface.name,
                            ip_str,
                            badge,
                            selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_advertise_ip_explicit(Some(ip_for_click.clone()), cx);
                        })),
                    );
                }

                if saved_missing {
                    if let Some(saved) = saved_ip {
                        let saved_click = saved.clone();
                        iface_list = iface_list.child(divider()).child(
                            iface_row(
                                gpui::ElementId::Name("set-iface-saved-offline".into()),
                                saved.clone(),
                                "Saved interface is currently unavailable".to_string(),
                                Some(("Offline", true)),
                                true,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_advertise_ip_explicit(Some(saved_click.clone()), cx);
                            })),
                        );
                    }
                }

                let listening_text = self
                    .state
                    .listening
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "Starting...".to_string());
                let paired_count = self.state.trusted.len();
                let nearby_count = self.state.peers.len();

                content = content
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(section_label("QR & VPN interface"))
                                    .child(
                                        secondary_btn("set-net-refresh", pal)
                                            .px_2()
                                            .py(px(3.))
                                            .text_xs()
                                            .child(
                                                svg()
                                                    .data(icons::ICON_REFRESH)
                                                    .size(px(11.))
                                                    .text_color(pal.text_primary),
                                            )
                                            .child("Refresh")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_settings_interfaces(cx);
                                            })),
                                    ),
                            )
                            .child(iface_list),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Status"))
                            .child(
                                settings_group().child(
                                    div()
                                        .px_3p5()
                                        .py_2p5()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(pal.text_muted)
                                                        .child("Listening address"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(pal.text_primary)
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .child(listening_text),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .flex()
                                                .flex_col()
                                                .items_end()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(pal.text_muted)
                                                        .child("Paired devices"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(pal.text_primary)
                                                        .child(paired_count.to_string()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .flex()
                                                .flex_col()
                                                .items_end()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(pal.text_muted)
                                                        .child("Nearby peers"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(pal.status_online)
                                                        .child(nearby_count.to_string()),
                                                ),
                                        ),
                                ),
                            ),
                    );
            }
            SettingsTab::About => {
                let (upd_label, upd_color, upd_bg, view_only) = match &self.update_state {
                    UpdateUiState::Idle => (
                        "GitHub Releases (SHA-256 verified)".to_string(),
                        pal.text_muted,
                        pal.track,
                        false,
                    ),
                    UpdateUiState::Checking => (
                        "Checking...".to_string(),
                        pal.accent_cyan,
                        pal.accent_soft,
                        false,
                    ),
                    UpdateUiState::UpToDate { latest } => (
                        format!("Up to date (v{latest})"),
                        pal.status_online,
                        pal.status_online_soft,
                        false,
                    ),
                    UpdateUiState::Available(info) => (
                        format!("v{} available", info.version),
                        pal.accent_cyan,
                        pal.accent_soft,
                        true,
                    ),
                    UpdateUiState::Downloading { info, .. } => (
                        format!("Downloading v{}...", info.version),
                        pal.accent_cyan,
                        pal.accent_soft,
                        true,
                    ),
                    UpdateUiState::Installing { version } => (
                        format!("Installing v{version}..."),
                        pal.status_online,
                        pal.status_online_soft,
                        true,
                    ),
                    UpdateUiState::Error { .. } => (
                        "Check failed".to_string(),
                        pal.status_danger,
                        pal.status_danger_soft,
                        false,
                    ),
                };

                let shortcut_row = |keys: &'static str, desc: &'static str| -> Div {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(div().text_xs().text_color(pal.text_secondary).child(desc))
                        .child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .py(px(1.))
                                .rounded_md()
                                .border_1()
                                .border_color(pal.border_subtle)
                                .bg(pal.bg_canvas)
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text_primary)
                                .child(keys),
                        )
                };

                content = content
                    .child(
                        settings_group().child(
                            div()
                                .p_3p5()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(img(self.brand_image.clone()).size(px(38.)).rounded_lg())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(pal.text_primary)
                                                        .child("aerodrop"),
                                                )
                                                .child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded_full()
                                                        .bg(pal.accent_soft)
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(pal.accent_cyan)
                                                        .child(format!(
                                                            "v{}",
                                                            env!("CARGO_PKG_VERSION")
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(pal.text_muted)
                                                .child("GPL-3.0-or-later · Copyright (C) 2026-2027 Jeremy Aliparo"),
                                        ),
                                ),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Software updates"))
                            .child(
                                settings_group()
                                    .child(
                                        div()
                                            .px_3p5()
                                            .py_2p5()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(pal.text_primary)
                                                            .child("Release channel"),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .child(
                                                                div()
                                                                    .px_2()
                                                                    .py(px(2.))
                                                                    .rounded_full()
                                                                    .bg(upd_bg)
                                                                    .text_xs()
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(upd_color)
                                                                    .child(upd_label),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                secondary_btn("set-check-updates", pal)
                                                    .flex_none()
                                                    .px_2p5()
                                                    .py(px(4.))
                                                    .text_xs()
                                                    .child(if view_only {
                                                        "View update"
                                                    } else {
                                                        "Check now"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.settings_open = false;
                                                        this.update_modal_open = true;
                                                        if !view_only {
                                                            this.check_for_updates_manual(cx);
                                                        } else {
                                                            cx.notify();
                                                        }
                                                    })),
                                            ),
                                    )
                                    .child(divider())
                                    .child(
                                        toggle_row(
                                            "set-auto-update",
                                            "Auto-check for updates on startup",
                                            "Turn off for strictly LAN-only use.",
                                            self.prefs.auto_check_updates,
                                            true,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_auto_check_updates(cx);
                                        })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(section_label("Legal & shortcuts"))
                            .child(
                                settings_group()
                                    .child(
                                        div()
                                            .id("set-legal")
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(pal.bg_hover))
                                            .px_3p5()
                                            .py_2p5()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(pal.text_primary)
                                                            .child("Licenses & copyright"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(pal.text_muted)
                                                            .child("View GPLv3 and third-party open-source notices."),
                                                    ),
                                            )
                                            .child(
                                                secondary_btn("set-legal-btn", pal)
                                                    .flex_none()
                                                    .px_2p5()
                                                    .py(px(4.))
                                                    .text_xs()
                                                    .child("View")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings_open = false;
                                                        this.legal_open = true;
                                                        cx.notify();
                                                    })),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.settings_open = false;
                                                this.legal_open = true;
                                                cx.notify();
                                            })),
                                    )
                                    .child(divider())
                                    .child(
                                        div()
                                            .px_3p5()
                                            .py_2p5()
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .child(shortcut_row("Ctrl+O", "Send files"))
                                            .child(shortcut_row("Ctrl+D", "Send folder"))
                                            .child(shortcut_row("Ctrl+V", "Paste text or image"))
                                            .child(shortcut_row("Ctrl+,", "Settings"))
                                            .child(shortcut_row("F5", "Refresh devices"))
                                            .child(shortcut_row("Esc", "Close modal")),
                                    ),
                            ),
                    );
            }
        }

        let footer_left = if let Some(ver) = update_available_ver {
            div()
                .id("set-footer-update")
                .cursor_pointer()
                .px_2p5()
                .py(px(4.))
                .rounded_full()
                .bg(pal.accent_soft)
                .border_1()
                .border_color(pal.accent_primary)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.accent_cyan)
                .child(format!("Update v{ver} available"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.settings_open = false;
                    this.update_modal_open = true;
                    cx.notify();
                }))
                .into_any_element()
        } else {
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child("Changes save automatically")
                .into_any_element()
        };

        div()
            .id("settings-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .px_4()
            .py_6()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.settings_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .id("settings-dialog")
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .w(px(660.))
                    .max_w_full()
                    .h(px(500.))
                    .max_h_full()
                    .overflow_hidden()
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .flex()
                    .flex_row()
                    .shadow_lg()
                    .child(nav_rail)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_none()
                                    .px_5()
                                    .py_3p5()
                                    .border_b_1()
                                    .border_color(pal.border_subtle)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(pal.text_primary)
                                                    .child(tab.title()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(pal.text_muted)
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .child(tab.subtitle()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("set-close-x")
                                            .cursor_pointer()
                                            .flex_none()
                                            .size(px(28.))
                                            .rounded_lg()
                                            .hover(move |s| s.bg(pal.bg_hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                svg()
                                                    .data(icons::ICON_X)
                                                    .size(px(14.))
                                                    .text_color(pal.text_secondary),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.settings_open = false;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .id(tab.scroll_id())
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .px_5()
                                    .py_4()
                                    .child(content),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .px_5()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(pal.border_subtle)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(footer_left)
                                    .child(
                                        primary_btn("set-close", pal)
                                            .px_3p5()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Done")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.settings_open = false;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    fn legal_modal(&self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let tab = self.legal_tab;
        let active_lines: &'static Vec<String> = if tab == 0 {
            static NOTICE_GPL_LINES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
            NOTICE_GPL_LINES.get_or_init(|| {
                let mut out: Vec<String> = LEGAL_NOTICE.lines().map(|s| s.to_string()).collect();
                out.push(String::new());
                out.extend(LEGAL_GPL.lines().map(|s| s.to_string()));
                out
            })
        } else {
            static THIRD_PARTY_LINES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
            THIRD_PARTY_LINES
                .get_or_init(|| LEGAL_THIRD_PARTY.lines().map(|s| s.to_string()).collect())
        };
        let line_count = active_lines.len();
        let text_color = pal.text_secondary;
        let list = uniform_list("legal-scroll", line_count, move |range, _, _| {
            range
                .map(|i| {
                    let line = active_lines
                        .get(i)
                        .map(|s| s.as_str())
                        .unwrap_or_default()
                        .to_string();
                    div()
                        .h(px(17.))
                        .text_xs()
                        .text_color(text_color)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(line)
                })
                .collect()
        })
        .flex_1()
        .min_h_0()
        .w_full();

        div()
            .id("legal-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .px_4()
            .py_6()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.legal_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .occlude()
                    .w(px(640.))
                    .h(px(520.))
                    .max_h_full()
                    .overflow_hidden()
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .shadow_lg()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child("Licenses & copyright"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_muted)
                                            .child("Copyright (C) 2026-2027 Jeremy Aliparo · GPL-3.0-or-later"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .flex_row()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .id("legal-tab-gpl")
                                            .cursor_pointer()
                                            .whitespace_nowrap()
                                            .px_2p5()
                                            .py(px(4.))
                                            .rounded_full()
                                            .bg(if tab == 0 {
                                                pal.accent_soft
                                            } else {
                                                pal.bg_subtle
                                            })
                                            .border_1()
                                            .border_color(if tab == 0 {
                                                pal.accent_primary
                                            } else {
                                                pal.border_subtle
                                            })
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if tab == 0 {
                                                pal.accent_cyan
                                            } else {
                                                pal.text_secondary
                                            })
                                            .child("Notice & GPLv3")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.legal_tab = 0;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("legal-tab-third-party")
                                            .cursor_pointer()
                                            .whitespace_nowrap()
                                            .px_2p5()
                                            .py(px(4.))
                                            .rounded_full()
                                            .bg(if tab == 1 {
                                                pal.accent_soft
                                            } else {
                                                pal.bg_subtle
                                            })
                                            .border_1()
                                            .border_color(if tab == 1 {
                                                pal.accent_primary
                                            } else {
                                                pal.border_subtle
                                            })
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if tab == 1 {
                                                pal.accent_cyan
                                            } else {
                                                pal.text_secondary
                                            })
                                            .child("Third-Party Licenses")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.legal_tab = 1;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .rounded_xl()
                            .border_1()
                            .border_color(pal.border_subtle)
                            .bg(pal.bg_subtle)
                            .p_3()
                            .flex()
                            .flex_col()
                            .child(list),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child("CLI: aerodrop --license"),
                            )
                            .child(
                                primary_btn("legal-close", pal)
                                    .px_3p5()
                                    .py(px(5.))
                                    .text_xs()
                                    .child("Close")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.legal_open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }

    fn update_modal(&self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let active_transfer = self.has_active_transfer();
        let auto_on = self.prefs.auto_check_updates;
        let busy_updating = matches!(
            self.update_state,
            UpdateUiState::Downloading { .. } | UpdateUiState::Installing { .. }
        );

        let mut body = div().flex().flex_col().gap_3();

        // Header
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pal.text_primary)
                                .child("Software updates"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(pal.text_muted)
                                .child(format!(
                                    "Current version: v{}",
                                    env!("CARGO_PKG_VERSION")
                                )),
                        ),
                ),
        );

        // Auto-check toggle
        body = body.child(
            div()
                .id("update-auto-toggle")
                .cursor_pointer()
                .rounded_xl()
                .border_1()
                .border_color(pal.border_subtle)
                .bg(pal.bg_subtle)
                .hover(move |s| s.border_color(pal.border_strong))
                .px_3()
                .py_2()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text_primary)
                                .child("Auto-check for updates on startup"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(pal.text_muted)
                                .child("Turn off for strictly LAN-only use."),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .px_2()
                        .py(px(3.))
                        .rounded_full()
                        .bg(if auto_on {
                            pal.status_online_soft
                        } else {
                            pal.track
                        })
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if auto_on {
                            pal.status_online
                        } else {
                            pal.text_muted
                        })
                        .child(if auto_on { "On" } else { "Off" }),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_auto_check_updates(cx);
                })),
        );

        // Status section + action buttons
        let mut release_link = RELEASES_PAGE_URL.to_string();
        let mut primary_action = None;
        let mut show_check_btn = false;

        match &self.update_state {
            UpdateUiState::Idle => {
                show_check_btn = true;
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(pal.text_secondary)
                        .child("Checks GitHub Releases over HTTPS and verifies SHA-256 checksums before replacing this binary."),
                );
            }
            UpdateUiState::Checking => {
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(pal.text_secondary)
                        .child("Checking GitHub Releases for a newer version…"),
                );
            }
            UpdateUiState::UpToDate { latest } => {
                show_check_btn = true;
                body = body.child(
                    div()
                        .rounded_xl()
                        .bg(pal.status_online_soft)
                        .px_3()
                        .py_2()
                        .text_xs()
                        .text_color(pal.status_online)
                        .child(format!("You are up to date (latest: v{latest}).")),
                );
            }
            UpdateUiState::Available(info) => {
                release_link = info.release_url.clone();
                let notes = if info.notes.is_empty() {
                    "No release notes provided.".to_string()
                } else {
                    info.notes.clone()
                };
                body = body
                    .child(
                        div()
                            .rounded_xl()
                            .bg(pal.accent_soft)
                            .border_1()
                            .border_color(pal.accent_primary)
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.accent_cyan)
                                    .child(format!("Update available: v{}", info.version)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_secondary)
                                    .child(format!(
                                        "{} ({})",
                                        info.asset_name,
                                        fmt_bytes(info.asset_size)
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("update-notes-scroll")
                            .max_h(px(150.))
                            .overflow_y_scroll()
                            .rounded_xl()
                            .border_1()
                            .border_color(pal.border_subtle)
                            .bg(pal.bg_subtle)
                            .p_3()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(notes),
                    );
                if active_transfer {
                    body = body.child(
                        div()
                            .text_xs()
                            .text_color(pal.status_warning)
                            .child("Wait for active transfers to finish before installing."),
                    );
                } else {
                    let info_clone = info.clone();
                    primary_action = Some(
                        primary_btn("update-install-btn", pal)
                            .px_3p5()
                            .py(px(5.))
                            .text_xs()
                            .child("Update & Restart")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.install_update(info_clone.clone(), cx);
                            })),
                    );
                }
            }
            UpdateUiState::Downloading {
                info,
                downloaded,
                total,
            } => {
                release_link = info.release_url.clone();
                let frac = if *total > 0 {
                    (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let label = if *total > 0 {
                    format!(
                        "Downloading v{}… {} / {} ({:.0}%)",
                        info.version,
                        fmt_bytes(*downloaded),
                        fmt_bytes(*total),
                        frac * 100.0
                    )
                } else {
                    format!("Downloading v{}… {}", info.version, fmt_bytes(*downloaded))
                };
                body = body
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_primary)
                            .child(label),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(6.))
                            .rounded_full()
                            .bg(pal.track)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(frac))
                                    .rounded_full()
                                    .bg(pal.accent_primary),
                            ),
                    );
            }
            UpdateUiState::Installing { version } => {
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(pal.status_online)
                        .child(format!("Verified v{version}. Restarting aerodrop…")),
                );
            }
            UpdateUiState::Error {
                message,
                release_url,
            } => {
                release_link = release_url.clone();
                show_check_btn = true;
                body = body.child(
                    div()
                        .rounded_xl()
                        .bg(pal.status_danger_soft)
                        .px_3()
                        .py_2()
                        .text_xs()
                        .text_color(pal.status_danger)
                        .child(message.clone()),
                );
            }
        }

        // Footer buttons
        let mut right_actions = div().flex().flex_row().gap_2();
        if !busy_updating {
            right_actions = right_actions.child(
                secondary_btn("update-close-btn", pal)
                    .px_3()
                    .py(px(5.))
                    .text_xs()
                    .child("Close")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_modal_open = false;
                        cx.notify();
                    })),
            );
        }
        if show_check_btn {
            right_actions = right_actions.child(
                primary_btn("update-check-btn", pal)
                    .px_3p5()
                    .py(px(5.))
                    .text_xs()
                    .child("Check now")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.check_for_updates_manual(cx);
                    })),
            );
        } else if let Some(btn) = primary_action {
            right_actions = right_actions.child(btn);
        }

        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    secondary_btn("update-open-releases", pal)
                        .px_2p5()
                        .py(px(5.))
                        .text_xs()
                        .child("Open Releases")
                        .on_click(cx.listener(move |_, _, _, _| {
                            open_url(&release_link);
                        })),
                )
                .child(right_actions),
        );

        div()
            .id("update-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if !matches!(
                    this.update_state,
                    UpdateUiState::Downloading { .. } | UpdateUiState::Installing { .. }
                ) {
                    this.update_modal_open = false;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .occlude()
                    .w(px(440.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .shadow_lg()
                    .child(body),
            )
    }

    fn text_send_modal(&self, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let draft_len = self.text_draft.len();
        let draft_display = if self.text_draft.is_empty() {
            "Type or paste text or a link…".to_string()
        } else {
            format!("{}|", self.text_draft)
        };
        let mut peer_row = div().flex().flex_row().flex_wrap().gap_1p5();
        let trusted_ids: Vec<&str> = self
            .state
            .trusted
            .iter()
            .map(|d| d.device_id.as_str())
            .collect();
        let nearby_text_peers: Vec<_> = self
            .state
            .peers
            .iter()
            .filter(|p| !trusted_ids.contains(&p.device_id.as_str()))
            .collect();
        let has_any_text_target = !self.state.trusted.is_empty() || !nearby_text_peers.is_empty();
        for dev in &self.state.trusted {
            let selected = self.text_target_id.as_deref() == Some(dev.device_id.as_str());
            let id = dev.device_id.clone();
            let online = self.state.is_online(&dev.device_id);
            peer_row = peer_row.child(
                div()
                    .id(gpui::ElementId::Name(format!("txt-peer-{}", dev.device_id).into()))
                    .cursor_pointer()
                    .px_2p5()
                    .py(px(4.))
                    .rounded_full()
                    .border_1()
                    .border_color(if selected {
                        pal.accent_primary
                    } else {
                        pal.border_subtle
                    })
                    .bg(if selected {
                        pal.accent_soft
                    } else {
                        pal.bg_subtle
                    })
                    .text_xs()
                    .text_color(if selected {
                        pal.accent_cyan
                    } else if online {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    })
                    .child(dev.name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.text_target_id = Some(id.clone());
                        cx.notify();
                    })),
            );
        }
        for peer in &nearby_text_peers {
            let selected = self.text_target_id.as_deref() == Some(peer.device_id.as_str());
            let id = peer.device_id.clone();
            peer_row = peer_row.child(
                div()
                    .id(gpui::ElementId::Name(format!("txt-nearby-{}", peer.device_id).into()))
                    .cursor_pointer()
                    .px_2p5()
                    .py(px(4.))
                    .rounded_full()
                    .border_1()
                    .border_color(if selected {
                        pal.accent_primary
                    } else {
                        pal.border_subtle
                    })
                    .bg(if selected {
                        pal.accent_soft
                    } else {
                        pal.bg_subtle
                    })
                    .text_xs()
                    .text_color(if selected {
                        pal.accent_cyan
                    } else {
                        pal.text_primary
                    })
                    .child(format!("{} · Nearby", peer.name))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.text_target_id = Some(id.clone());
                        cx.notify();
                    })),
            );
        }

        div()
            .id("text-send-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.text_send_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .occlude()
                    .w(px(440.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child("Send text or link"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child("Sent encrypted over TLS 1.3. Enter to send, Shift+Enter for newline."),
                            ),
                    )
                    .child(if !has_any_text_target {
                        div()
                            .text_xs()
                            .text_color(pal.status_warning)
                            .child("No devices found on Wi-Fi yet.")
                    } else {
                        peer_row
                    })
                    .child(
                        div()
                            .id("text-draft-scroll")
                            .min_h(px(72.))
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .rounded_xl()
                            .border_1()
                            .border_color(pal.accent_primary)
                            .bg(pal.bg_subtle)
                            .p_3()
                            .text_xs()
                            .text_color(if self.text_draft.is_empty() {
                                pal.text_muted
                            } else {
                                pal.text_primary
                            })
                            .child(draft_display),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child(format!("{draft_len} / {MAX_TEXT_DROP_BYTES} B")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2()
                                    .child(
                                        secondary_btn("text-send-cancel", pal)
                                            .px_3()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.text_send_open = false;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        primary_btn("text-send-submit", pal)
                                            .px_3p5()
                                            .py(px(5.))
                                            .text_xs()
                                            .child("Send")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_text_drop(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    fn text_offer_modal(&self, offer: TextOfferInfo, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let now = Instant::now();
        let rem_secs = offer.remaining_secs(now);
        div()
            .id("text-offer-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .occlude()
                    .w(px(420.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child(format!("Text from {}", offer.from_name)),
                                    )
                                    .when(!offer.is_paired, |el| {
                                        el.child(
                                            div()
                                                .px_2()
                                                .py(px(2.))
                                                .rounded_full()
                                                .bg(pal.status_warning_soft)
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(pal.status_warning)
                                                .child("Nearby"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child(if let Some(code) = &offer.verification_code {
                                        format!(
                                            "Code {code} · {} · {rem_secs}s",
                                            fmt_bytes(offer.byte_len)
                                        )
                                    } else {
                                        format!("{} · {rem_secs}s", fmt_bytes(offer.byte_len))
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("text-offer-preview")
                            .max_h(px(140.))
                            .overflow_y_scroll()
                            .rounded_xl()
                            .border_1()
                            .border_color(pal.border_subtle)
                            .bg(pal.bg_subtle)
                            .p_3()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(offer.preview),
                    )
                    .child(
                        div()
                            .id("text-offer-aa")
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(
                                div()
                                    .size(px(14.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(if self.text_offer_auto_accept {
                                        pal.accent_primary
                                    } else {
                                        pal.border_strong
                                    })
                                    .bg(if self.text_offer_auto_accept {
                                        pal.accent_primary
                                    } else {
                                        pal.bg_subtle
                                    }),
                            )
                            .child(if offer.is_paired {
                                format!("Always auto-accept from {}", offer.from_name)
                            } else {
                                format!("Trust & pair {} for future transfers", offer.from_name)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.text_offer_auto_accept = !this.text_offer_auto_accept;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(
                                secondary_btn("text-offer-decline", pal)
                                    .text_xs()
                                    .child("Decline")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.respond_text_offer(false, cx);
                                    })),
                            )
                            .child(
                                primary_btn("text-offer-accept", pal)
                                    .text_xs()
                                    .child("Accept")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.respond_text_offer(true, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn offer_modal(&self, offer: OfferInfo, pal: Palette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let now = Instant::now();
        let rem_secs = offer.remaining_secs(now);
        let rem_frac = offer.remaining_fraction(now);
        let ring_color = if rem_secs <= 15 {
            pal.status_warning
        } else {
            pal.accent_primary
        };
        let auto_checked = self.offer_auto_accept;

        let mut list = div()
            .rounded_xl()
            .border_1()
            .border_color(pal.border_subtle)
            .bg(pal.bg_subtle)
            .p_3()
            .flex()
            .flex_col()
            .gap_1p5();

        for e in offer.entries.iter().take(6) {
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_color(pal.text_primary)
                            .child(e.rel_path.clone()),
                    )
                    .when(!e.is_dir, |el| {
                        el.child(
                            div()
                                .text_color(pal.text_muted)
                                .flex_none()
                                .child(fmt_bytes(e.size)),
                        )
                    }),
            );
        }
        if offer.entries.len() > 6 {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child(format!("+ {} more item(s)", offer.entries.len() - 6)),
            );
        }

        div()
            .id("offer-scrim")
            .occlude()
            .absolute()
            .inset_0()
            .bg(pal.scrim)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .occlude()
                    .w(px(440.))
                    .rounded_2xl()
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_elevated)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3p5()
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .relative()
                                    .size(px(48.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(widgets::countdown_ring(
                                        rem_frac,
                                        ring_color.into(),
                                        pal.track.into(),
                                    ))
                                    .child(
                                        div()
                                            .absolute()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text_primary)
                                            .child(format!("{rem_secs}s")),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(pal.text_primary)
                                                    .child(format!(
                                                        "Incoming from {}",
                                                        offer.from_name
                                                    )),
                                            )
                                            .when(!offer.is_paired, |el| {
                                                el.child(
                                                    div()
                                                        .px_2()
                                                        .py(px(2.))
                                                        .rounded_full()
                                                        .bg(pal.status_warning_soft)
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(pal.status_warning)
                                                        .child("Nearby"),
                                                )
                                            })
                                            .when(!self.state.pending_offers.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .px_2()
                                                        .py(px(2.))
                                                        .rounded_full()
                                                        .bg(pal.accent_soft)
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(pal.accent_cyan)
                                                        .child(format!(
                                                            "+{} waiting",
                                                            self.state.pending_offers.len()
                                                        )),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(pal.text_muted)
                                            .child(if offer.is_paired {
                                                format!(
                                                    "{} item(s) · {} · verified identity",
                                                    offer.entries.len(),
                                                    fmt_bytes(offer.total_bytes)
                                                )
                                            } else {
                                                let code = offer
                                                    .verification_code
                                                    .as_deref()
                                                    .unwrap_or("----");
                                                format!(
                                                    "{} item(s) · {} · Code {code}",
                                                    offer.entries.len(),
                                                    fmt_bytes(offer.total_bytes)
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .child(list)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .when_some(offer.free_bytes, |el, free| {
                                let low = free < offer.total_bytes;
                                el.child(
                                    div()
                                        .px_2p5()
                                        .py_1()
                                        .rounded_lg()
                                        .bg(if low {
                                            pal.status_danger_soft
                                        } else {
                                            pal.bg_subtle
                                        })
                                        .border_1()
                                        .border_color(if low {
                                            pal.status_danger
                                        } else {
                                            pal.border_subtle
                                        })
                                        .text_xs()
                                        .text_color(if low {
                                            pal.status_danger
                                        } else {
                                            pal.text_muted
                                        })
                                        .child(if low {
                                            format!(
                                                "Low disk space: {} free at {} ({} incoming)",
                                                fmt_bytes(free),
                                                offer.dest_dir.display(),
                                                fmt_bytes(offer.total_bytes)
                                            )
                                        } else {
                                            format!(
                                                "Saving to {} ({} free)",
                                                offer.dest_dir.display(),
                                                fmt_bytes(free)
                                            )
                                        }),
                                )
                            })
                            .when(offer.has_executable, |el| {
                                el.child(
                                    div()
                                        .px_2p5()
                                        .py_1()
                                        .rounded_lg()
                                        .bg(pal.status_warning_soft)
                                        .border_1()
                                        .border_color(pal.status_warning)
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.status_warning)
                                        .child("Contains executable or script file(s). Only accept from senders you trust."),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("offer-auto-accept")
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .size(px(16.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(if auto_checked {
                                        pal.accent_primary
                                    } else {
                                        pal.border_strong
                                    })
                                    .bg(if auto_checked {
                                        pal.accent_primary
                                    } else {
                                        pal.bg_subtle
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(auto_checked, |el| {
                                        el.child(
                                            svg()
                                                .data(icons::ICON_CHECK)
                                                .size(px(11.))
                                                .text_color(rgb(0xFFFFFF)),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_secondary)
                                    .child(if offer.is_paired {
                                        format!(
                                            "Always auto-accept future transfers from {}",
                                            offer.from_name
                                        )
                                    } else {
                                        format!(
                                            "Trust & pair {} for future transfers",
                                            offer.from_name
                                        )
                                    }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.offer_auto_accept = !this.offer_auto_accept;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(
                                secondary_btn("offer-decline", pal)
                                    .text_xs()
                                    .child("Decline (Esc)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.respond_offer(false, cx);
                                    })),
                            )
                            .child(
                                secondary_btn("offer-accept-to", pal)
                                    .text_xs()
                                    .child("Accept to…")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.accept_offer_to_folder(cx);
                                    })),
                            )
                            .child(
                                primary_btn("offer-accept", pal)
                                    .text_xs()
                                    .child("Accept (Enter)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.respond_offer(true, cx);
                                    })),
                            ),
                    ),
            )
    }
}

fn clipboard_image_filename(format: ImageFormat) -> String {
    let ext = format.extension();
    let ts = aerodrop_core::update::now_unix_secs();
    format!("clipboard-{ts}.{ext}")
}

const LEGAL_NOTICE: &str = include_str!("../../../NOTICE");
const LEGAL_GPL: &str = include_str!("../../../LICENSE");
const LEGAL_THIRD_PARTY: &str = include_str!("../../../THIRD_PARTY_LICENSES.txt");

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

fn open_url(url: &str) {
    if !url.starts_with("https://github.com/") {
        return;
    }
    open_external_url(url);
}

fn open_external_url(url: &str) {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return;
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(test)]
mod legal_tests {
    use super::*;

    #[test]
    fn embedded_legal_notices_are_present() {
        assert!(LEGAL_NOTICE.contains("Copyright (C) 2026-2027 Jeremy Aliparo"));
        assert!(LEGAL_NOTICE.contains("GNU General Public License"));
        assert!(LEGAL_GPL.contains("GNU GENERAL PUBLIC LICENSE"));
        assert!(LEGAL_GPL.contains("Version 3, 29 June 2007"));
        assert!(LEGAL_THIRD_PARTY.contains("gpui"));
        assert!(LEGAL_THIRD_PARTY.contains("rustls"));
        assert!(LEGAL_THIRD_PARTY.contains("ring"));
        assert!(LEGAL_THIRD_PARTY.contains("androidx.camera:camera-core"));
        assert!(LEGAL_THIRD_PARTY.contains("com.google.zxing:core"));
    }

    #[test]
    fn settings_tabs_and_organize_examples_are_valid() {
        let mut scroll_ids = std::collections::HashSet::new();
        for tab in SettingsTab::ALL {
            assert!(!tab.label().is_empty());
            assert!(!tab.title().is_empty());
            assert!(!tab.subtitle().is_empty());
            assert!(!tab.icon().is_empty());
            assert!(
                scroll_ids.insert(tab.scroll_id()),
                "duplicate scroll_id for {:?}",
                tab
            );
        }
        assert_eq!(organize_mode_example(OrganizeMode::Flat), "Downloads/photo.jpg");
        assert_eq!(
            organize_mode_example(OrganizeMode::ByDevice),
            "Downloads/My Phone/photo.jpg"
        );
        assert_eq!(
            organize_mode_example(OrganizeMode::ByDate),
            "Downloads/2027-01-02/photo.jpg"
        );
    }
}
