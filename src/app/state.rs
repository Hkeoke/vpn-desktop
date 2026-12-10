use crate::config::{AppConfig, ProxyConfig, VpnProfile};
use crate::ipc::HelperHealthReport;
use crate::vpn::{HelperStatus, VpnEvent, VpnManager, VpnStatus};
use eframe::egui::{self, Color32, FontDefinitions, Visuals};

#[derive(Debug, Clone, PartialEq)]
pub enum Tab {
    Connect,
    Profiles,
    Proxies,
}

pub enum FormAction<T> {
    Save { value: T, is_new: bool },
    Cancel,
    Continue { value: T, is_new: bool },
}

#[derive(Debug, Clone)]
pub struct Notification {
    pub text: String,
    pub is_error: bool,
}

use crate::app::tray::TrayAction;
use crossbeam_channel::Receiver;
use std::sync::{Arc, Mutex};

pub struct App {
    pub config: AppConfig,
    pub vpn: VpnManager,
    pub current_tab: Tab,
    pub proxy_only_mode: bool,
    pub selected_profile_id: Option<String>,
    pub selected_proxy_id: Option<String>,
    pub vpn_status: VpnStatus,
    pub helper_status: HelperStatus,
    pub helper_health_report: Option<HelperHealthReport>,
    pub logs: Vec<String>,
    pub profile_form: Option<(VpnProfile, bool)>,
    pub proxy_form: Option<(ProxyConfig, bool)>,
    pub notification: Option<Notification>,
    pub tray_rx: Option<Receiver<TrayAction>>,
    pub tray_ctx: Option<Arc<Mutex<Option<egui::Context>>>>,
    pub tray_handle: Option<ksni::blocking::Handle<crate::app::tray::VpnTray>>,
    pub is_window_visible: bool,

    // Estado de reconexión automática
    pub user_wants_connected: bool,
    pub auto_reconnect_at: Option<std::time::Instant>,
    pub reconnect_attempt: u32,
    pub last_disconnect_reason: Option<String>,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        tray_rx: Option<Receiver<TrayAction>>,
        tray_ctx: Option<Arc<Mutex<Option<egui::Context>>>>,
        tray_handle: Option<ksni::blocking::Handle<crate::app::tray::VpnTray>>,
    ) -> Self {
        install_theme_and_fonts(&cc.egui_ctx);

        let config = AppConfig::load();

        // Restaurar las selecciones persistidas, validando que los IDs siguen existiendo.
        // Si un ID guardado ya no corresponde a un perfil/proxy existente, se cae al primero disponible.
        let selected_profile_id = config
            .selected_profile_id
            .as_deref()
            .filter(|id| config.find_profile(id).is_some())
            .map(|id| id.to_string())
            .or_else(|| config.vpn_profiles.first().map(|p| p.id.clone()));

        let selected_proxy_id = config
            .selected_proxy_id
            .as_deref()
            .filter(|id| config.find_proxy(id).is_some())
            .map(|id| id.to_string())
            .or_else(|| config.proxy_configs.first().map(|p| p.id.clone()));

        let proxy_only_mode = config.proxy_only_mode
            || (selected_profile_id.is_none() && selected_proxy_id.is_some());

        Self {
            config,
            vpn: VpnManager::new(),
            current_tab: Tab::Connect,
            proxy_only_mode,
            selected_profile_id,
            selected_proxy_id,
            vpn_status: VpnStatus::Disconnected,
            helper_status: HelperStatus::unknown(),
            helper_health_report: None,
            logs: Vec::new(),
            profile_form: None,
            proxy_form: None,
            notification: None,
            tray_rx,
            tray_ctx,
            tray_handle,
            is_window_visible: true,
            user_wants_connected: false,
            auto_reconnect_at: None,
            reconnect_attempt: 0,
            last_disconnect_reason: None,
        }
    }

    /// Sincroniza las selecciones del runtime con AppConfig y guarda en disco.
    pub fn save_config(&mut self) {
        self.config.proxy_only_mode = self.proxy_only_mode;
        self.config.selected_profile_id = self.selected_profile_id.clone();
        self.config.selected_proxy_id = self.selected_proxy_id.clone();

        if let Err(e) = self.config.save() {
            self.notify_error(format!("Error al guardar la configuración: {}", e));
        }
    }

    pub fn notify_error(&mut self, msg: impl Into<String>) {
        self.notification = Some(Notification {
            text: msg.into(),
            is_error: true,
        });
    }

    pub fn cancel_reconnect(&mut self) {
        self.user_wants_connected = false;
        self.auto_reconnect_at = None;
        self.reconnect_attempt = 0;
        self.last_disconnect_reason = None;
        self.vpn.disconnect();
    }

    pub fn poll_vpn_events(&mut self) {
        for event in self.vpn.poll() {
            match event {
                VpnEvent::Log(line) => {
                    self.logs.push(line);
                    if self.logs.len() > 3000 {
                        self.logs.drain(..500);
                    }
                }
                VpnEvent::StatusChanged(status) => {
                    self.vpn_status = status.clone();
                    if let Some(tray) = &mut self.tray_handle {
                        let is_connected = matches!(status, VpnStatus::Connected);
                        let _ = tray.update(|t| {
                            t.is_connected = is_connected;
                        });
                    }

                    match &status {
                        VpnStatus::Connected => {
                            self.user_wants_connected = true;
                            self.auto_reconnect_at = None;
                            self.reconnect_attempt = 0;
                            self.last_disconnect_reason = None;
                        }
                        VpnStatus::Connecting => {
                            self.auto_reconnect_at = None;
                        }
                        VpnStatus::Failed(err) => {
                            let lower = err.to_ascii_lowercase();
                            let is_auth_failure = lower.contains("auth_failed")
                                || lower.contains("authentication failed")
                                || lower.contains("autenticación fallida")
                                || lower.contains("http 407")
                                || lower.contains("contraseña")
                                || lower.contains("credencial");

                            if is_auth_failure {
                                self.user_wants_connected = false;
                                self.auto_reconnect_at = None;
                                self.reconnect_attempt = 0;
                                self.notify_error(
                                    "Fallo de autenticación. Revisa tus credenciales de VPN o proxy.",
                                );
                            } else if self.user_wants_connected
                                && self.config.settings.auto_reconnect
                            {
                                self.reconnect_attempt += 1;
                                self.last_disconnect_reason = Some(err.clone());
                                let base_delay =
                                    self.config.settings.reconnect_delay_secs.max(1) as u64;
                                let backoff =
                                    ((self.reconnect_attempt as u64).saturating_sub(1) * 2).min(15);
                                let delay = (base_delay + backoff).clamp(2, 30);
                                self.auto_reconnect_at = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_secs(delay),
                                );
                            }
                        }
                        VpnStatus::Disconnected => {
                            if self.user_wants_connected && self.config.settings.auto_reconnect {
                                self.reconnect_attempt += 1;
                                let base_delay =
                                    self.config.settings.reconnect_delay_secs.max(1) as u64;
                                let backoff =
                                    ((self.reconnect_attempt as u64).saturating_sub(1) * 2).min(15);
                                let delay = (base_delay + backoff).clamp(2, 30);
                                self.auto_reconnect_at = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_secs(delay),
                                );
                            }
                        }
                    }
                }
                VpnEvent::HelperStatusChanged(status) => {
                    self.helper_status = status;
                }
                VpnEvent::HealthReportChanged(status) => {
                    self.helper_health_report = Some(status);
                }
            }
        }
    }
}

fn install_theme_and_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    ctx.set_fonts(fonts);

    let mut visuals = Visuals::dark();
    visuals.override_text_color = Some(Color32::from_rgb(232, 236, 241));
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(15, 23, 42);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.widgets.active.bg_fill = Color32::from_rgb(29, 78, 216);
    visuals.widgets.open.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.panel_fill = Color32::from_rgb(8, 15, 28);
    visuals.window_fill = Color32::from_rgb(11, 18, 32);
    visuals.extreme_bg_color = Color32::from_rgb(3, 7, 18);
    visuals.faint_bg_color = Color32::from_rgb(20, 28, 45);
    visuals.code_bg_color = Color32::from_rgb(15, 23, 42);
    visuals.hyperlink_color = Color32::from_rgb(96, 165, 250);
    visuals.warn_fg_color = Color32::from_rgb(251, 191, 36);
    visuals.error_fg_color = Color32::from_rgb(248, 113, 113);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 8.0);
    style.spacing.window_margin = egui::Margin::same(12.0);
    style.visuals.window_rounding = egui::Rounding::same(10.0);
    style.visuals.menu_rounding = egui::Rounding::same(10.0);
    style.visuals.widgets.noninteractive.rounding = egui::Rounding::same(10.0);
    style.visuals.widgets.inactive.rounding = egui::Rounding::same(10.0);
    style.visuals.widgets.hovered.rounding = egui::Rounding::same(10.0);
    style.visuals.widgets.active.rounding = egui::Rounding::same(10.0);
    style.visuals.widgets.open.rounding = egui::Rounding::same(10.0);
    ctx.set_style(style);
}
