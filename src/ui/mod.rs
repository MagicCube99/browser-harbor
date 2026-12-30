//! egui application shell.

mod chrome_plus;
mod dialogs;
mod localization;
mod network;
mod self_update;
pub mod trial;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Layout, Margin, Stroke, TextStyle,
};

use localization::{
    LocalizedResponse as _, LocalizedUi as _, RichText, localized, localized_button, select_label,
    set_language, upstream_check_status,
};

use crate::{
    app::{
        AppState,
        operation::{
            CachedReleaseMetadata, MetadataSource, OperationController, OperationMode,
            OperationPhase, StartOperationRequest, UpstreamCheck, start_operation,
        },
    },
    config::ConfigError,
    domain::{
        release::{CpuBuild, ProviderKind, ReleaseChannel},
        settings::{Language, ThemeMode, WindowPosition},
        target::{BrowserFamily, ChromePlusMode, SupportLevel, TargetId},
        version::{LocalVersion, VersionRelation, VersionSource, compare_versions},
    },
    infra::windows::{folder_picker, shortcut::create_browser_shortcut},
    services::{
        health::{HealthAspect, HealthReport, HealthState, ProgramIdentity},
        update_check::{LatestAppRelease, latest_release},
        version_probe::{VersionProbeError, locate_executable, probe_local_version},
    },
};

pub const APP_TITLE: &str = "Browser Harbor";
pub const SINGLE_INSTANCE_NAME: &str = r"Local\BrowserHarbor.SingleInstance";
pub const BODY_FONT_SIZE: f32 = 12.5;
pub(super) const FIELD_LABEL_WIDTH: f32 = 116.0;
const RELEASES_URL: &str = "https://github.com/MagicCube99/browser-harbor/releases";
const GITEE_RELEASES_URL: &str = "https://gitee.com/MagicCube99/browser-harbor/releases";
pub(super) const CHROME_PLUS_SOURCE_URL: &str = "https://github.com/Bush2021/chrome_plus";

#[derive(Clone, Copy)]
pub(super) struct ThemePalette {
    canvas: Color32,
    panel: Color32,
    surface: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    control: Color32,
    hover: Color32,
    accent: Color32,
    accent_soft: Color32,
    accent_text: Color32,
    success: Color32,
    success_soft: Color32,
    warning: Color32,
    warning_soft: Color32,
    error: Color32,
    error_soft: Color32,
}

const LIGHT_PALETTE: ThemePalette = ThemePalette {
    canvas: Color32::from_rgb(0xF3, 0xF4, 0xF6),
    panel: Color32::from_rgb(0xF8, 0xF9, 0xFB),
    surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    border: Color32::from_rgb(0xDF, 0xE3, 0xE8),
    text: Color32::from_rgb(0x1F, 0x23, 0x28),
    muted: Color32::from_rgb(0x63, 0x6B, 0x75),
    control: Color32::from_rgb(0xFC, 0xFD, 0xFE),
    hover: Color32::from_rgb(0xEE, 0xF4, 0xFA),
    accent: Color32::from_rgb(0x00, 0x67, 0xC0),
    accent_soft: Color32::from_rgb(0xDF, 0xEF, 0xFC),
    accent_text: Color32::from_rgb(0x00, 0x3E, 0x73),
    success: Color32::from_rgb(0x0F, 0x7B, 0x0F),
    success_soft: Color32::from_rgb(0xE8, 0xF7, 0xE8),
    warning: Color32::from_rgb(0x8A, 0x4B, 0x00),
    warning_soft: Color32::from_rgb(0xFF, 0xF4, 0xD6),
    error: Color32::from_rgb(0xB4, 0x23, 0x18),
    error_soft: Color32::from_rgb(0xFD, 0xEC, 0xEA),
};

const DARK_PALETTE: ThemePalette = ThemePalette {
    canvas: Color32::from_rgb(0x1E, 0x1F, 0x22),
    panel: Color32::from_rgb(0x25, 0x26, 0x2A),
    surface: Color32::from_rgb(0x2B, 0x2D, 0x31),
    border: Color32::from_rgb(0x3A, 0x3D, 0x42),
    text: Color32::from_rgb(0xF2, 0xF3, 0xF5),
    muted: Color32::from_rgb(0xA6, 0xAC, 0xB5),
    control: Color32::from_rgb(0x30, 0x33, 0x39),
    hover: Color32::from_rgb(0x38, 0x3E, 0x46),
    accent: Color32::from_rgb(0x4C, 0xC2, 0xFF),
    accent_soft: Color32::from_rgb(0x17, 0x3B, 0x56),
    accent_text: Color32::from_rgb(0xBC, 0xEB, 0xFF),
    success: Color32::from_rgb(0x6C, 0xCB, 0x5F),
    success_soft: Color32::from_rgb(0x18, 0x35, 0x1E),
    warning: Color32::from_rgb(0xF3, 0xC6, 0x77),
    warning_soft: Color32::from_rgb(0x3B, 0x2F, 0x1A),
    error: Color32::from_rgb(0xFF, 0xB4, 0xAB),
    error_soft: Color32::from_rgb(0x3F, 0x23, 0x24),
};

pub fn configure_context(ctx: &egui::Context, theme_mode: ThemeMode) {
    configure_fonts(ctx);
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut style = (*ctx.style_of(theme)).clone();
        style.text_styles = [
            (
                TextStyle::Heading,
                FontId::new(15.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Body,
                FontId::new(BODY_FONT_SIZE, FontFamily::Proportional),
            ),
            (
                TextStyle::Button,
                FontId::new(BODY_FONT_SIZE, FontFamily::Proportional),
            ),
            (
                TextStyle::Small,
                FontId::new(10.5, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(12.0, FontFamily::Monospace),
            ),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(7.0, 5.0);
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
        style.spacing.interact_size = egui::vec2(28.0, 24.0);
        style.spacing.window_margin = Margin::same(8);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.scroll = egui::style::ScrollStyle::floating();
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating_width = 4.0;
        style.visuals = windows_11_visuals(theme);
        ctx.set_style_of(theme, style);
    }
    apply_theme_preference(ctx, theme_mode);
}

pub fn apply_theme_preference(ctx: &egui::Context, theme: ThemeMode) {
    ctx.set_theme(match theme {
        ThemeMode::System => egui::ThemePreference::System,
        ThemeMode::Light => egui::ThemePreference::Light,
        ThemeMode::Dark => egui::ThemePreference::Dark,
    });
}

pub(super) fn palette(ui: &egui::Ui) -> ThemePalette {
    match ui.ctx().theme() {
        egui::Theme::Light => LIGHT_PALETTE,
        egui::Theme::Dark => DARK_PALETTE,
    }
}

fn theme_label(theme: ThemeMode) -> &'static str {
    match theme {
        ThemeMode::System => "跟随系统",
        ThemeMode::Light => "浅色",
        ThemeMode::Dark => "深色",
    }
}

fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::empty();
    let font_dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let mut proportional = Vec::new();
    if let Some(bytes) = load_first_font(&font_dir, &["SegUIVar.ttf", "segoeui.ttf"]) {
        fonts
            .font_data
            .insert("Segoe UI".to_owned(), Arc::new(FontData::from_owned(bytes)));
        proportional.push("Segoe UI".to_owned());
    }
    if let Some(bytes) = load_first_font(&font_dir, &["msyh.ttc", "msyh.ttf", "simsun.ttc"]) {
        fonts.font_data.insert(
            "Microsoft YaHei".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        proportional.push("Microsoft YaHei".to_owned());
    }
    if proportional.is_empty()
        && let Some(bytes) = load_first_font(&font_dir, &["arial.ttf", "tahoma.ttf"])
    {
        fonts.font_data.insert(
            "Windows UI".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        proportional.push("Windows UI".to_owned());
    }
    fonts
        .families
        .insert(FontFamily::Proportional, proportional.clone());

    let mut monospace = Vec::new();
    if let Some(bytes) = load_first_font(&font_dir, &["consola.ttf"]) {
        fonts
            .font_data
            .insert("Consolas".to_owned(), Arc::new(FontData::from_owned(bytes)));
        monospace.push("Consolas".to_owned());
    }
    monospace.extend(proportional);
    fonts.families.insert(FontFamily::Monospace, monospace);
    ctx.set_fonts(fonts);
}

fn load_first_font(font_dir: &std::path::Path, names: &[&str]) -> Option<Vec<u8>> {
    names
        .iter()
        .find_map(|name| std::fs::read(font_dir.join(name)).ok())
}

fn windows_11_visuals(theme: egui::Theme) -> egui::Visuals {
    let palette = match theme {
        egui::Theme::Light => LIGHT_PALETTE,
        egui::Theme::Dark => DARK_PALETTE,
    };
    let mut visuals = match theme {
        egui::Theme::Light => egui::Visuals::light(),
        egui::Theme::Dark => egui::Visuals::dark(),
    };
    let radius = CornerRadius::same(6);
    visuals.weak_text_color = Some(palette.muted);
    visuals.panel_fill = palette.canvas;
    visuals.window_fill = palette.surface;
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = palette.control;
    visuals.text_edit_bg_color = Some(palette.surface);
    visuals.faint_bg_color = palette.panel;
    visuals.warn_fg_color = palette.warning;
    visuals.error_fg_color = palette.error;
    visuals.hyperlink_color = palette.accent;
    visuals.selection.bg_fill = palette.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0, palette.accent_text);
    visuals.interact_cursor = None;
    visuals.disabled_alpha = 0.42;
    visuals.button_frame = true;
    visuals.collapsing_header_frame = false;

    visuals.widgets.noninteractive.bg_fill = palette.surface;
    visuals.widgets.noninteractive.weak_bg_fill = palette.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, palette.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text);
    visuals.widgets.noninteractive.corner_radius = radius;

    visuals.widgets.inactive.bg_fill = palette.control;
    visuals.widgets.inactive.weak_bg_fill = palette.control;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, palette.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, palette.text);
    visuals.widgets.inactive.corner_radius = radius;

    visuals.widgets.hovered.bg_fill = palette.hover;
    visuals.widgets.hovered.weak_bg_fill = palette.hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, palette.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, palette.text);
    visuals.widgets.hovered.corner_radius = radius;

    visuals.widgets.active.bg_fill = palette.accent_soft;
    visuals.widgets.active.weak_bg_fill = palette.accent_soft;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, palette.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, palette.accent_text);
    visuals.widgets.active.corner_radius = radius;

    visuals.widgets.open = visuals.widgets.active;
    visuals
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum DetailTab {
    #[default]
    Overview,
    Network,
    ChromePlus,
}

#[derive(Debug, thiserror::Error)]
pub enum SelfUpdateFlushError {
    #[error("cannot flush before self-update while a background operation is active")]
    ActiveOperation,
    #[error("cannot flush before self-update while a channel observation is running")]
    ChannelObservation,
    #[error("cannot flush before self-update while manager configuration is being rebuilt")]
    RebuildingConfig,
    #[error("cannot flush before self-update while configuration failed to load")]
    StartupError,
    #[error(
        "cannot flush before self-update while a configuration repair or relocation is pending"
    )]
    PendingConfigurationRepair,
    #[error(transparent)]
    Config(#[from] ConfigError),
}

pub struct BrowserHarborApp {
    state: AppState,
    active_tab: DetailTab,
    startup_error: Option<String>,
    status_message: Option<String>,
    latest_versions: BTreeMap<(TargetId, ReleaseChannel, CpuBuild), UpstreamCheck>,
    checked_releases: BTreeMap<(TargetId, ReleaseChannel, CpuBuild), CachedReleaseMetadata>,
    checked_sources: BTreeMap<(TargetId, ReleaseChannel, CpuBuild), (ProviderKind, String)>,
    auto_checked_keys: BTreeSet<(TargetId, ReleaseChannel, CpuBuild)>,
    auto_check_enabled: bool,
    chrome_plus_latest: BTreeMap<TargetId, String>,
    chrome_plus_versions: BTreeMap<TargetId, Option<String>>,
    chrome_plus_ini_loaded: BTreeSet<TargetId>,
    local_versions: BTreeMap<TargetId, LocalVersionState>,
    catsxp_observation: Option<crate::services::catsxp::Observation>,
    channel_observations: BTreeMap<TargetId, crate::services::installed_channel::Observation>,
    channel_receiver: Option<(
        TargetId,
        PathBuf,
        crate::domain::release::InstalledChannelIdentity,
        std::sync::mpsc::Receiver<Option<crate::services::installed_channel::Observation>>,
    )>,
    health_dialog: Option<HealthDialog>,
    same_version_prompt: Option<SameVersionPrompt>,
    chrome_plus_update_prompt: Option<ChromePlusUpdatePrompt>,
    browser_upgrade_prompt: Option<BrowserUpgradePrompt>,
    channel_mismatch_prompt: Option<ChannelMismatchPrompt>,
    program_identity: ProgramIdentity,
    identity_prompt: Option<IdentityPrompt>,
    operation: Option<OperationController>,
    operation_phase: Option<OperationPhase>,
    accelerator_input: String,
    app_update_receiver: Option<std::sync::mpsc::Receiver<Option<LatestAppRelease>>>,
    app_update_checked: bool,
    available_app_update: Option<LatestAppRelease>,
    observed_window_position: Option<WindowPosition>,
    pending_window_position: Option<WindowPosition>,
    window_position_changed_at: Option<Instant>,
    close_after_operation: bool,
    close_after_self_update: bool,
    rebuilding_config: bool,
    self_update: self_update::SelfUpdateState,
    startup_occupancy: Option<crate::infra::windows::app_update::StartupOccupancy>,
}

#[derive(Debug, Clone)]
enum LocalVersionState {
    Detected(LocalVersion),
    MissingDirectory(PathBuf),
    Incomplete(PathBuf),
    Unavailable(String),
}

#[derive(Debug, Clone)]
struct SameVersionPrompt {
    current_version: String,
    upstream: UpstreamCheck,
    channel_change_confirmed: bool,
}

#[derive(Debug, Clone)]
struct ChromePlusUpdatePrompt {
    target: TargetId,
    current_version: Option<String>,
    latest_version: String,
}

#[derive(Debug, Clone)]
struct BrowserUpgradePrompt {
    target: TargetId,
    current_browser: String,
    upstream_browser: String,
    chrome_plus_current: String,
    chrome_plus_latest: String,
    replace_same_version: bool,
}

#[derive(Debug, Clone)]
struct IdentityPrompt {
    target: TargetId,
    actual: TargetId,
    product_name: String,
    replace_same_version: bool,
}

#[derive(Debug, Clone)]
struct ChannelMismatchPrompt {
    target: TargetId,
    current_channel: String,
    selected_channel: ReleaseChannel,
    local_version: String,
    product_name: String,
}

#[derive(Debug, Clone)]
struct HealthDialog {
    target: TargetId,
    report: HealthReport,
    pending_relocation: Option<crate::domain::settings::TargetConfig>,
    relocation_warning: Option<String>,
    confirming_repair: bool,
}

impl BrowserHarborApp {
    pub fn new(state: AppState) -> Self {
        let observed_window_position = state.draft().window_position;
        let mut app = Self {
            state,
            active_tab: DetailTab::Overview,
            startup_error: None,
            status_message: None,
            latest_versions: BTreeMap::new(),
            checked_releases: BTreeMap::new(),
            checked_sources: BTreeMap::new(),
            auto_checked_keys: BTreeSet::new(),
            auto_check_enabled: !cfg!(test),
            chrome_plus_latest: BTreeMap::new(),
            chrome_plus_versions: BTreeMap::new(),
            chrome_plus_ini_loaded: BTreeSet::new(),
            local_versions: BTreeMap::new(),
            catsxp_observation: None,
            channel_observations: BTreeMap::new(),
            channel_receiver: None,
            health_dialog: None,
            same_version_prompt: None,
            chrome_plus_update_prompt: None,
            browser_upgrade_prompt: None,
            channel_mismatch_prompt: None,
            program_identity: ProgramIdentity::NoExecutable,
            identity_prompt: None,
            operation: None,
            operation_phase: None,
            accelerator_input: String::new(),
            app_update_receiver: None,
            app_update_checked: false,
            available_app_update: None,
            observed_window_position,
            pending_window_position: None,
            window_position_changed_at: None,
            close_after_operation: false,
            close_after_self_update: false,
            rebuilding_config: false,
            self_update: self_update::SelfUpdateState::default(),
            startup_occupancy: None,
        };
        let target = app.state.selected_target();
        app.refresh_local_version(target);
        app.refresh_program_identity(target);
        app
    }

    pub fn with_startup_error(state: AppState, error: impl Into<String>) -> Self {
        Self {
            startup_error: Some(error.into()),
            ..Self::new(state)
        }
    }

    /// Normal startup constructor retaining the startup gate occupancy for this process.
    /// A missing occupancy (unsupported/read-only location) still starts normally with manual
    /// release links only.
    pub fn with_startup_occupancy(
        state: AppState,
        occupancy: Option<crate::infra::windows::app_update::StartupOccupancy>,
    ) -> Self {
        let mut app = Self::new(state);
        app.install_startup_occupancy(occupancy);
        app
    }

    pub fn with_startup_error_and_occupancy(
        state: AppState,
        error: impl Into<String>,
        occupancy: Option<crate::infra::windows::app_update::StartupOccupancy>,
    ) -> Self {
        let mut app = Self::with_startup_occupancy(state, occupancy);
        app.startup_error = Some(error.into());
        app
    }

    /// Normal startup with a non-fatal status notice (for example an unfinished update that
    /// fell back to the old version or a cleanup warning) while retaining the occupancy.
    pub fn with_startup_notice_and_occupancy(
        state: AppState,
        notice: impl Into<String>,
        occupancy: Option<crate::infra::windows::app_update::StartupOccupancy>,
    ) -> Self {
        let mut app = Self::with_startup_occupancy(state, occupancy);
        app.status_message = Some(notice.into());
        app
    }

    #[cfg(test)]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    fn self_update_blocker(&self) -> Option<SelfUpdateFlushError> {
        if self.operation.is_some() {
            return Some(SelfUpdateFlushError::ActiveOperation);
        }
        if self.channel_receiver.is_some() {
            return Some(SelfUpdateFlushError::ChannelObservation);
        }
        if self.rebuilding_config {
            return Some(SelfUpdateFlushError::RebuildingConfig);
        }
        if self.startup_error.is_some() {
            return Some(SelfUpdateFlushError::StartupError);
        }
        if self
            .health_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.confirming_repair || dialog.pending_relocation.is_some())
        {
            return Some(SelfUpdateFlushError::PendingConfigurationRepair);
        }
        None
    }

    /// Saves pending configuration and the latest observed window position,
    /// then freezes every UI configuration and window-position write for the
    /// self-update handoff. Rejected or failed flushes leave the UI usable.
    pub fn flush_for_self_update(&mut self) -> Result<(), SelfUpdateFlushError> {
        if let Some(blocker) = self.self_update_blocker() {
            return Err(blocker);
        }
        if self.state.is_write_frozen() {
            return Err(SelfUpdateFlushError::Config(ConfigError::WriteFrozen {
                path: self.state.config_path().to_path_buf(),
            }));
        }
        if let Some(position) = self.observed_window_position
            && self.state.draft().window_position != Some(position)
        {
            self.state
                .update_draft(|settings| settings.window_position = Some(position));
        }
        self.pending_window_position = None;
        self.window_position_changed_at = None;
        self.state.flush_for_self_update()?;
        Ok(())
    }

    fn maybe_check_app_update(&mut self) {
        if !self.auto_check_enabled || self.app_update_checked || self.state.is_write_frozen() {
            return;
        }
        self.app_update_checked = true;
        let network = self.state.draft().network.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        self.app_update_receiver = Some(receiver);
        std::thread::spawn(move || {
            let release = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .and_then(|runtime| runtime.block_on(latest_release(&network)).ok());
            let _ = sender.send(release);
        });
    }

    fn poll_app_update(&mut self) {
        if self.state.is_write_frozen() {
            self.app_update_receiver = None;
            return;
        }
        let Some(receiver) = self.app_update_receiver.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(Some(release)) => {
                if compare_versions(env!("CARGO_PKG_VERSION"), &release.version)
                    == VersionRelation::UpstreamNewer
                {
                    self.available_app_update = Some(release);
                }
                self.app_update_receiver = None;
            }
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.app_update_receiver = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    fn refresh_local_version(&mut self, target: TargetId) {
        let config = self.state.draft().targets[&target].clone();
        let state = match self.state.resolve_operation_paths(config) {
            Err(error) => LocalVersionState::Unavailable(error.to_string()),
            Ok(config) => {
                let Some(root) = config.browser_root.as_deref() else {
                    self.local_versions.insert(
                        target,
                        LocalVersionState::Unavailable("浏览器根目录未配置".to_owned()),
                    );
                    return;
                };
                if !root.is_dir() {
                    LocalVersionState::MissingDirectory(root.to_path_buf())
                } else if let Some(program) = config.browser_directory.as_deref() {
                    if !program.is_dir() {
                        LocalVersionState::MissingDirectory(program.to_path_buf())
                    } else {
                        match probe_local_version(target, program) {
                            Ok(probe) => {
                                let mut version = probe.version;
                                if target == TargetId::Catsxp {
                                    if let Some(observation) = self
                                        .catsxp_observation
                                        .as_ref()
                                        .filter(|value| value.is_current(program, &version))
                                    {
                                        version = observation.build.version.clone();
                                    } else {
                                        self.catsxp_observation = None;
                                    }
                                }
                                LocalVersionState::Detected(LocalVersion {
                                    version,
                                    source: probe.source,
                                })
                            }
                            Err(VersionProbeError::ExecutableNotFound(path)) => {
                                LocalVersionState::Incomplete(path)
                            }
                            Err(error) => LocalVersionState::Unavailable(error.to_string()),
                        }
                    }
                } else {
                    LocalVersionState::Unavailable("程序目录未配置".to_owned())
                }
            }
        };
        self.local_versions.insert(target, state);
        self.start_channel_observation(target);
    }

    fn start_channel_observation(&mut self, target: TargetId) {
        if self.state.is_write_frozen() || self.self_update.blocks_forms() {
            return;
        }
        let Some(config) = self.state.draft().targets.get(&target) else {
            return;
        };
        let Some(identity) = config.installed_channel.clone() else {
            return;
        };
        let Some(program) = config
            .browser_directory
            .as_deref()
            .and_then(|path| resolve_preview_path(self.state.tool_root(), path))
        else {
            return;
        };
        if self
            .channel_observations
            .get(&target)
            .is_some_and(|observation| {
                observation.identity == identity
                    && observation.is_current(target, &program, &identity.version)
            })
        {
            return;
        }
        if self
            .channel_receiver
            .as_ref()
            .is_some_and(|(pending, path, record, _)| {
                *pending == target && path == &program && record == &identity
            })
        {
            return;
        }
        self.channel_observations.remove(&target);
        let (sender, receiver) = std::sync::mpsc::channel();
        let pending_program = program.clone();
        let pending_identity = identity.clone();
        std::thread::spawn(move || {
            let result = crate::services::installed_channel::observe(
                target,
                &program,
                Some(&identity),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .ok()
            .flatten();
            let _ = sender.send(result);
        });
        self.channel_receiver = Some((target, pending_program, pending_identity, receiver));
    }

    fn poll_channel_observation(&mut self) {
        let Some((target, pending_program, pending_identity, receiver)) = &self.channel_receiver
        else {
            return;
        };
        let target = *target;
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        let stale = self
            .state
            .draft()
            .targets
            .get(&target)
            .is_some_and(|config| {
                config.installed_channel.as_ref() != Some(pending_identity)
                    || config
                        .browser_directory
                        .as_deref()
                        .and_then(|path| resolve_preview_path(self.state.tool_root(), path))
                        .as_ref()
                        != Some(pending_program)
            });
        self.channel_receiver = None;
        if let Some(observation) = result
            && self
                .state
                .draft()
                .targets
                .get(&target)
                .is_some_and(|config| {
                    config.installed_channel.as_ref() == Some(&observation.identity)
                        && config
                            .browser_directory
                            .as_deref()
                            .and_then(|path| resolve_preview_path(self.state.tool_root(), path))
                            .is_some_and(|program| {
                                observation.is_current(
                                    target,
                                    &program,
                                    &observation.identity.version,
                                )
                            })
                })
        {
            self.channel_observations.insert(target, observation);
        }
        if stale {
            self.start_channel_observation(target);
        }
    }

    fn refresh_program_identity(&mut self, target: TargetId) {
        let config = self.state.draft().targets[&target].clone();
        self.program_identity = self
            .state
            .resolve_operation_paths(config)
            .ok()
            .and_then(|config| config.browser_directory)
            .map_or(ProgramIdentity::NoExecutable, |program| {
                self.state.inspect_program_identity(target, &program)
            });
    }

    fn open_health_dialog(&mut self) {
        let target = self.state.selected_target();
        let report = match self.state.inspect_target_health(target) {
            Ok(report) => report,
            Err(error) => {
                self.status_message = Some(format!("无法检查配置：{error}"));
                return;
            }
        };
        self.health_dialog = Some(HealthDialog {
            target,
            report,
            pending_relocation: None,
            relocation_warning: None,
            confirming_repair: false,
        });
    }

    fn current_channel_label(
        &self,
        target: TargetId,
        version: &str,
        product_name: &str,
    ) -> Option<&'static str> {
        if target == TargetId::Catsxp {
            return self
                .catsxp_observation
                .as_ref()
                .filter(|value| value.build.version == version)
                .map(|value| value.build.channel.display_name());
        }
        if let Some(observation) = self.channel_observations.get(&target)
            && let Some(config) = self.state.draft().targets.get(&target)
            && let Some(program) = config
                .browser_directory
                .as_deref()
                .and_then(|path| resolve_preview_path(self.state.tool_root(), path))
            && observation.is_current(target, &program, version)
        {
            return Some(observation.identity.channel.display_name());
        }
        installed_channel_label(target, version, product_name)
    }

    fn repair_current_chromeplus_paths(&mut self) {
        let target = self.state.selected_target();
        match self.state.repair_chromeplus_paths(target) {
            Ok(repair) => {
                self.status_message = Some(format!(
                    "Chrome++ 路径已修复；原配置备份到 {}",
                    repair.backup_path.display()
                ));
                self.open_health_dialog();
            }
            Err(error) => {
                self.status_message = Some(format!("修复 Chrome++ 路径失败：{error}"));
            }
        }
    }

    fn repair_current_portable_paths(&mut self) {
        let target = self.state.selected_target();
        match self.state.repair_portable_paths(target) {
            Ok(repair) => {
                self.status_message = Some(format!(
                    "便携配置已修复；原配置备份到 {}",
                    repair.backup_path.display()
                ));
                self.open_health_dialog();
            }
            Err(error) => {
                self.status_message = Some(format!("修复便携配置失败：{error}"));
            }
        }
    }

    fn stage_relocation(&mut self, new_root: PathBuf) {
        let target = self.state.selected_target();
        match self.state.relocate_target(target, &new_root) {
            Ok(config) => {
                let identity = config
                    .browser_directory
                    .as_deref()
                    .map_or(ProgramIdentity::NoExecutable, |program| {
                        self.state.inspect_program_identity(target, program)
                    });
                let warning = (!matches!(identity, ProgramIdentity::Match { .. }))
                    .then(|| "无法确认该程序属于当前浏览器；应用前请确认目录选择正确。".to_owned());
                if let Some(dialog) = &mut self.health_dialog {
                    dialog.pending_relocation = Some(config);
                    dialog.relocation_warning = warning;
                }
                self.status_message = Some("请确认重新定位后的路径".to_owned());
            }
            Err(error) => {
                self.status_message = Some(format!("重新定位失败：{error}"));
            }
        }
    }

    fn apply_staged_relocation(&mut self) {
        let Some(dialog) = self.health_dialog.clone() else {
            return;
        };
        let Some(config) = dialog.pending_relocation else {
            return;
        };
        let new_root = config.browser_root.clone().unwrap_or_default();
        self.update_target_config(dialog.target, config.clone());
        self.open_health_dialog();
        self.status_message = Some(format!("已重新定位到：{}", new_root.display()));
        self.refresh_local_version(dialog.target);
    }

    fn detected_local_version(&self, target: TargetId) -> Option<&LocalVersion> {
        match self.local_versions.get(&target) {
            Some(LocalVersionState::Detected(version)) => Some(version),
            _ => None,
        }
    }

    fn chrome_plus_running_process_count(&self, target: TargetId) -> Result<usize, String> {
        let config = self.state.draft().targets[&target].clone();
        let config = self
            .state
            .resolve_operation_paths(config)
            .map_err(|error| error.to_string())?;
        let program = config
            .browser_directory
            .as_deref()
            .ok_or_else(|| "程序目录未配置".to_owned())?;
        self.state
            .count_running_processes(program)
            .map_err(|error| error.to_string())
    }

    fn chrome_plus_pending_update(
        &self,
        target: TargetId,
        config: &crate::domain::settings::TargetConfig,
    ) -> Option<(String, String)> {
        chrome_plus_ini_path(target, config, self.state.tool_root())?;
        let current = self
            .chrome_plus_versions
            .get(&target)
            .cloned()
            .flatten()
            .or_else(|| config.chrome_plus_version.clone())?;
        let latest = self.chrome_plus_latest.get(&target)?.clone();
        (compare_versions(&current, &latest) == VersionRelation::UpstreamNewer)
            .then_some((current, latest))
    }

    pub(super) fn request_chrome_plus_update(
        &mut self,
        target: TargetId,
        current_version: Option<String>,
        latest_version: String,
    ) {
        match self.chrome_plus_running_process_count(target) {
            Ok(0) => {
                self.chrome_plus_update_prompt = Some(ChromePlusUpdatePrompt {
                    target,
                    current_version,
                    latest_version,
                });
                self.status_message = None;
            }
            Ok(count) => {
                self.status_message = Some(chrome_plus_running_message(
                    self.state.draft().language,
                    target,
                    count,
                ));
            }
            Err(error) => {
                self.status_message = Some(format!("无法检查浏览器运行状态：{error}"));
            }
        }
    }

    fn confirm_chrome_plus_update(&mut self) {
        let Some(prompt) = self.chrome_plus_update_prompt.clone() else {
            return;
        };
        match self.chrome_plus_running_process_count(prompt.target) {
            Ok(0) => {
                self.chrome_plus_update_prompt = None;
                self.state.select(prompt.target);
                self.start_operation_checked_with_expected(
                    OperationMode::ChromePlusInstall,
                    false,
                    false,
                    Some(prompt.latest_version),
                    false,
                );
            }
            Ok(count) => {
                self.chrome_plus_update_prompt = None;
                self.status_message = Some(chrome_plus_running_message(
                    self.state.draft().language,
                    prompt.target,
                    count,
                ));
            }
            Err(error) => {
                self.chrome_plus_update_prompt = None;
                self.status_message = Some(format!("无法检查浏览器运行状态：{error}"));
            }
        }
    }

    fn latest_check(
        &self,
        target: TargetId,
        config: &crate::domain::settings::TargetConfig,
    ) -> Option<&UpstreamCheck> {
        self.latest_versions
            .get(&(target, config.channel, config.cpu_build))
    }

    fn cached_release(
        &self,
        target: TargetId,
        config: &crate::domain::settings::TargetConfig,
    ) -> Option<CachedReleaseMetadata> {
        self.checked_releases
            .get(&(target, config.channel, config.cpu_build))
            .filter(|cached| {
                cached.is_fresh()
                    && cached.release.target == target
                    && cached.release.channel == config.channel
                    && cached.release.cpu_build == config.cpu_build
            })
            .cloned()
    }

    fn maybe_auto_check(
        &mut self,
        target: TargetId,
        config: &crate::domain::settings::TargetConfig,
    ) {
        if !self.auto_check_enabled
            || !self.state.draft().auto_check_metadata
            || self.startup_error.is_some()
            || self.operation.is_some()
            || self.state.is_write_frozen()
            || self.self_update.blocks_forms()
        {
            return;
        }
        let key = (target, config.channel, config.cpu_build);
        if self.latest_versions.contains_key(&key) || !self.auto_checked_keys.insert(key) {
            return;
        }
        self.start_operation(OperationMode::Check, false);
    }

    fn record_checked_release(
        &mut self,
        target: TargetId,
        check: UpstreamCheck,
        release: crate::domain::release::ReleaseDescriptor,
    ) {
        let key = (target, check.channel, check.cpu_build);
        self.latest_versions.insert(key, check.clone());
        self.checked_sources
            .insert(key, (release.provider, release.source.clone()));
        self.checked_releases.insert(
            key,
            CachedReleaseMetadata {
                check,
                release,
                observed_at: unix_timestamp(),
            },
        );
    }

    fn request_install_action(&mut self) {
        let target = self.state.selected_target();
        self.refresh_local_version(target);
        let config = self.state.draft().targets[&target].clone();
        let current = self.detected_local_version(target).cloned();
        let upstream = self.latest_check(target, &config).cloned();
        let chrome_plus_update = self.chrome_plus_pending_update(target, &config);
        let product_name = match &self.program_identity {
            ProgramIdentity::Match { product_name } | ProgramIdentity::Unknown { product_name } => {
                product_name.as_str()
            }
            ProgramIdentity::NoExecutable | ProgramIdentity::Mismatch { .. } => "",
        };
        if let Some(current) = &current
            && let Some(current_channel) =
                self.current_channel_label(target, &current.version, product_name)
            && current_channel != config.channel.display_name()
        {
            self.status_message = Some("现有安装渠道与当前选择不一致，等待确认".to_owned());
            self.channel_mismatch_prompt = Some(ChannelMismatchPrompt {
                target,
                current_channel: current_channel.to_owned(),
                selected_channel: config.channel,
                local_version: current.version.clone(),
                product_name: product_name.to_owned(),
            });
            return;
        }
        if let (Some(current), Some(upstream)) = (current, upstream)
            && matches!(
                compare_versions(&current.version, &upstream.version),
                VersionRelation::Same | VersionRelation::UpstreamOlder
            )
        {
            if compare_versions(&current.version, &upstream.version) == VersionRelation::Same
                && let Some((chrome_plus_current, chrome_plus_latest)) = chrome_plus_update
            {
                self.status_message = Some("浏览器版本相同；替换操作还会更新 Chrome++".to_owned());
                self.browser_upgrade_prompt = Some(BrowserUpgradePrompt {
                    target,
                    current_browser: current.version.clone(),
                    upstream_browser: upstream.version.clone(),
                    chrome_plus_current,
                    chrome_plus_latest,
                    replace_same_version: true,
                });
                return;
            }
            self.status_message = Some("本地版本与上游版本相同，等待确认替换".to_owned());
            self.same_version_prompt = Some(SameVersionPrompt {
                current_version: current.version,
                upstream,
                channel_change_confirmed: false,
            });
            return;
        }
        if let Some((chrome_plus_current, chrome_plus_latest)) = chrome_plus_update {
            self.status_message = Some("浏览器升级还会更新 Chrome++，等待确认".to_owned());
            self.browser_upgrade_prompt = Some(BrowserUpgradePrompt {
                target,
                current_browser: self
                    .detected_local_version(target)
                    .map_or_else(|| "—".to_owned(), |version| version.version.clone()),
                upstream_browser: self
                    .latest_check(target, &config)
                    .map_or_else(|| "—".to_owned(), |check| check.version.clone()),
                chrome_plus_current,
                chrome_plus_latest,
                replace_same_version: false,
            });
            return;
        }
        self.start_operation(OperationMode::Install, false);
    }

    fn auto_save(&mut self) -> bool {
        if self.startup_error.is_some()
            || self.state.is_write_frozen()
            || self.self_update.blocks_forms()
        {
            return false;
        }
        match self.state.save_if_dirty() {
            Ok(_) => true,
            Err(error) => {
                let message = if error.is_permission_denied() {
                    localized(
                        "自动保存失败：当前目录受系统权限保护。请将程序移至普通用户目录，或以管理员身份运行。",
                    )
                } else {
                    format!("{}：{error}", localized("自动保存失败"))
                };
                self.status_message = Some(message);
                false
            }
        }
    }

    fn track_window_position(&mut self, ctx: &egui::Context, position: Option<WindowPosition>) {
        if self.state.is_write_frozen() {
            return;
        }
        let Some(position) = position else {
            return;
        };
        self.observed_window_position = Some(position);
        if self.state.draft().window_position == Some(position) {
            self.pending_window_position = None;
            self.window_position_changed_at = None;
            return;
        }
        if self.pending_window_position != Some(position) {
            self.pending_window_position = Some(position);
            self.window_position_changed_at = Some(Instant::now());
            ctx.request_repaint_after(Duration::from_millis(500));
            return;
        }
        if self
            .window_position_changed_at
            .is_some_and(|changed_at| changed_at.elapsed() >= Duration::from_millis(500))
        {
            self.state
                .update_draft(|settings| settings.window_position = Some(position));
            self.auto_save();
            self.pending_window_position = None;
            self.window_position_changed_at = None;
        }
    }

    fn flush_window_position(&mut self) {
        if self.state.is_write_frozen() {
            return;
        }
        if let Some(position) = self.observed_window_position
            && self.state.draft().window_position != Some(position)
        {
            self.state
                .update_draft(|settings| settings.window_position = Some(position));
            self.auto_save();
        }
    }

    fn start_operation(&mut self, mode: OperationMode, replace_same_version: bool) {
        self.start_operation_checked(mode, replace_same_version, false);
    }

    fn start_operation_checked(
        &mut self,
        mode: OperationMode,
        replace_same_version: bool,
        identity_confirmed: bool,
    ) {
        self.start_operation_checked_with_expected(
            mode,
            replace_same_version,
            identity_confirmed,
            None,
            false,
        );
    }

    fn start_operation_checked_with_expected(
        &mut self,
        mode: OperationMode,
        replace_same_version: bool,
        identity_confirmed: bool,
        chrome_plus_expected_version: Option<String>,
        channel_change_confirmed: bool,
    ) {
        if self.operation.is_some()
            || self.state.is_write_frozen()
            || self.self_update.blocks_forms()
        {
            return;
        }
        if self.state.draft() != self.state.saved() && !self.auto_save() {
            return;
        }
        let target = self.state.selected_target();
        self.refresh_local_version(target);
        let mut config = self.state.draft().targets[&target].clone();
        let current_version = self
            .detected_local_version(target)
            .map(|version| version.version.clone());
        if mode == OperationMode::Install
            && !replace_same_version
            && let Some(current) = current_version.as_ref()
            && let Some(upstream) = self.latest_check(target, &config).cloned()
            && compare_versions(current, &upstream.version) == VersionRelation::UpstreamOlder
        {
            self.same_version_prompt = Some(SameVersionPrompt {
                current_version: current.clone(),
                upstream,
                channel_change_confirmed,
            });
            self.status_message = Some(localized("降级需要确认，旧版可能无法读取现有用户数据"));
            return;
        }
        if matches!(
            mode,
            OperationMode::Install | OperationMode::ChromePlusInstall
        ) && config.browser_root.is_none()
        {
            self.status_message = Some("请先设置浏览器根目录".to_owned());
            return;
        }
        if matches!(
            mode,
            OperationMode::Install | OperationMode::ChromePlusInstall
        ) {
            config = match self.state.resolve_operation_paths(config) {
                Ok(config) => config,
                Err(error) => {
                    self.status_message = Some(error.to_string());
                    return;
                }
            };
        }
        if mode == OperationMode::Install
            && !identity_confirmed
            && let ProgramIdentity::Mismatch {
                actual,
                product_name,
            } = self.program_identity.clone()
        {
            self.identity_prompt = Some(IdentityPrompt {
                target,
                actual,
                product_name,
                replace_same_version,
            });
            self.status_message = Some("浏览器身份不一致，等待确认".to_owned());
            return;
        }
        if let Err(error) = crate::services::http::UrlRouter::validate_accelerators(
            &self.state.draft().network.accelerators,
        ) {
            self.status_message = Some(error);
            return;
        }
        let cached_release = (mode == OperationMode::Install)
            .then(|| self.cached_release(target, &config))
            .flatten();
        if mode == OperationMode::Check {
            let key = (target, config.channel, config.cpu_build);
            self.latest_versions.remove(&key);
            self.checked_sources.remove(&key);
            self.checked_releases.remove(&key);
        }
        self.status_message = None;
        self.operation_phase = Some(OperationPhase::Preparing);
        self.operation = Some(start_operation(StartOperationRequest {
            channel_change_confirmed,
            target,
            mode,
            target_config: config,
            network: self.state.draft().network.clone(),
            cache_dir: self.state.cache_dir(),
            current_version,
            chrome_plus_expected_version,
            replace_same_version,
            cached_release,
            allow_local_package: self.state.draft().show_local_package,
            allow_signed_metadata_cache: self.state.draft().use_signed_metadata_cache,
        }));
    }

    fn poll_operation(&mut self) {
        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(operation) = &self.operation {
            loop {
                match operation.receiver.try_recv() {
                    Ok(event) => events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let terminal_received = events.iter().any(|event| event.phase.is_terminal());
        for event in events {
            if event.phase.is_terminal() {
                self.operation = None;
            }
            match &event.phase {
                OperationPhase::ChannelIdentified { observation } => {
                    if let Some(observation) = observation {
                        self.channel_observations
                            .insert(event.target, observation.clone());
                    } else {
                        self.channel_observations.remove(&event.target);
                    }
                }
                OperationPhase::CatsxpIdentified { observation } => {
                    self.catsxp_observation = observation.clone();
                    self.refresh_local_version(TargetId::Catsxp);
                }
                OperationPhase::ChannelMismatch {
                    current_version,
                    current_channel,
                } => {
                    let selected_channel = self.state.draft().targets[&event.target].channel;
                    self.channel_mismatch_prompt = Some(ChannelMismatchPrompt {
                        target: event.target,
                        current_channel: current_channel.display_name().to_owned(),
                        selected_channel,
                        local_version: current_version.clone(),
                        product_name: String::new(),
                    });
                    self.status_message = Some(localized("现有安装渠道与当前选择不一致，等待确认"));
                }
                OperationPhase::Checked { check, release } => {
                    self.record_checked_release(event.target, check.clone(), release.clone());
                    let source = match check.source {
                        MetadataSource::Official => "上游版本",
                        MetadataSource::SignedManifest => "签名发布清单",
                        MetadataSource::SignedCache => "已缓存签名快照",
                        MetadataSource::Embedded => "内置签名快照",
                    };
                    self.status_message = Some(upstream_check_status(
                        event.target.display_name(),
                        source,
                        &check.version,
                        &checked_age(check.checked_at),
                    ));
                }
                OperationPhase::SameVersion {
                    current_version,
                    upstream,
                    release,
                    channel_change_confirmed,
                } => {
                    self.record_checked_release(event.target, upstream.clone(), release.clone());
                    self.status_message = Some("本地版本与上游版本相同，等待确认替换".to_owned());
                    self.same_version_prompt = Some(SameVersionPrompt {
                        current_version: current_version.clone(),
                        upstream: upstream.clone(),
                        channel_change_confirmed: *channel_change_confirmed,
                    });
                }
                OperationPhase::Installed { receipt } => {
                    if let Some(config) = self.state.draft().targets.get(&event.target) {
                        let key = (event.target, config.channel, config.cpu_build);
                        self.checked_releases.remove(&key);
                    }
                    self.chrome_plus_versions
                        .insert(event.target, receipt.chrome_plus_version.clone());
                    self.chrome_plus_ini_loaded.remove(&event.target);
                    let mut message = match self.state.record_install_success(event.target, receipt)
                    {
                        Ok(()) => match (
                            receipt.previous_chrome_plus_version.as_deref(),
                            receipt.chrome_plus_version.as_deref(),
                        ) {
                            (Some(previous), Some(current)) if previous != current => format!(
                                "{} {} 已安装；Chrome++ 已从 {previous} 更新到 {current}，请重新检查配置",
                                event.target.display_name(),
                                receipt.version
                            ),
                            _ => format!(
                                "{} {} 已安装",
                                event.target.display_name(),
                                receipt.version
                            ),
                        },
                        Err(error) => format!("安装完成，但保存状态失败：{error}"),
                    };
                    if let Some(config) = self.state.draft().targets.get(&event.target)
                        && config.auto_create_shortcut
                        && let Some(root) = config
                            .browser_root
                            .as_deref()
                            .and_then(|path| resolve_preview_path(self.state.tool_root(), path))
                    {
                        match create_auto_shortcut(
                            event.target,
                            config.auto_create_shortcut,
                            &root,
                            &receipt.browser_directory,
                        ) {
                            Ok(Some(path)) => {
                                message.push_str(&format!("；快捷方式已创建：{}", path.display()));
                            }
                            Ok(None) => {}
                            Err(error) => {
                                message.push_str(&format!("；自动创建快捷方式失败：{error}"));
                            }
                        }
                    }
                    self.status_message = Some(message);
                    if let Some(build) = receipt.catsxp_build.clone() {
                        self.catsxp_observation =
                            crate::services::catsxp::Observation::from_installed(
                                &receipt.browser_directory,
                                build,
                            )
                            .ok();
                    }
                    self.channel_observations.remove(&event.target);
                    if let Some(identity) = receipt.installed_channel.clone()
                        && let Ok(Some(observation)) =
                            crate::services::installed_channel::Observation::from_installed(
                                &receipt.browser_directory,
                                identity,
                            )
                    {
                        self.channel_observations.insert(event.target, observation);
                    }
                    self.refresh_local_version(event.target);
                }
                OperationPhase::ChromePlusChecked {
                    current_version,
                    latest_version,
                } => {
                    for target in TargetId::ALL
                        .into_iter()
                        .filter(|target| target.chrome_plus_mode() != ChromePlusMode::Disabled)
                    {
                        self.chrome_plus_latest
                            .insert(target, latest_version.clone());
                    }
                    self.status_message = Some(match current_version.as_deref() {
                        Some(current)
                            if compare_versions(current, latest_version)
                                == VersionRelation::Same =>
                        {
                            format!("Chrome++ 已是最新版本：{latest_version}")
                        }
                        Some(_) => format!("Chrome++ 发现上游版本：{latest_version}"),
                        None => format!("Chrome++ 最新版本：{latest_version}"),
                    });
                }
                OperationPhase::ChromePlusInstalled { version } => {
                    let mut config = self.state.draft().targets[&event.target].clone();
                    config.chrome_plus_version = Some(version.clone());
                    let saved = self.update_target_config(event.target, config);
                    self.chrome_plus_versions
                        .insert(event.target, Some(version.clone()));
                    self.chrome_plus_ini_loaded.remove(&event.target);
                    self.chrome_plus_latest
                        .insert(event.target, version.clone());
                    if saved {
                        self.status_message = Some(format!(
                            "Chrome++ 已更新到 {version}，浏览器数据和配置已保留"
                        ));
                    }
                }
                OperationPhase::MetadataRefreshed { generated_at } => {
                    self.latest_versions.clear();
                    self.checked_sources.clear();
                    self.checked_releases.clear();
                    self.auto_checked_keys.clear();
                    self.status_message = Some(format!(
                        "{}（{}）",
                        localized("校验信息已更新"),
                        localized(checked_age(*generated_at))
                    ));
                }
                OperationPhase::Cancelled => {
                    self.status_message = Some("任务已取消".to_owned());
                }
                OperationPhase::Failed { .. } => {
                    self.status_message = None;
                }
                OperationPhase::Notice(message) => {
                    self.status_message = Some(message.clone());
                }
                _ => {}
            }
            self.operation_phase = Some(event.phase);
        }
        if disconnected && !terminal_received {
            self.operation = None;
            self.status_message = None;
            self.operation_phase = Some(OperationPhase::Failed {
                message: localized(
                    "后台任务意外中断，请重试；上次安装若未完成，将先恢复后重新安装。",
                ),
            });
        }
    }

    fn handle_window_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|input| input.viewport().close_requested()) {
            if self.self_update.confirmation_open() {
                self.cancel_signed_update_confirmation();
            }
            if let Some(operation) = &self.operation {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_after_operation = true;
                if self
                    .operation_phase
                    .as_ref()
                    .is_none_or(operation_cancelable)
                {
                    operation.cancel();
                    self.status_message = Some(localized("正在取消任务，完成后关闭窗口"));
                } else {
                    self.status_message = Some(localized("正在安全完成安装，请等待后关闭窗口"));
                }
            } else if self.self_update.is_job_active() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_after_self_update = true;
                if self.self_update.phase() == self_update::SignedUpdatePhase::Preparing {
                    if !self.self_update.cancel_requested() {
                        self.cancel_signed_update_download();
                        self.status_message = Some(localized("正在取消更新，完成后关闭窗口"));
                    }
                } else {
                    self.status_message = Some(localized("正在完成更新，请等待后关闭窗口"));
                }
            }
        }
        if self.close_after_operation && self.operation.is_none() {
            self.close_after_operation = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.close_after_self_update && !self.self_update.is_job_active() {
            self.close_after_self_update = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn select_target(&mut self, target: TargetId) {
        if self.state.is_write_frozen() || self.self_update.blocks_forms() {
            return;
        }
        let previous = self.state.selected_target();
        if self.state.draft() != self.state.saved() && !self.auto_save() {
            return;
        }
        self.state.select(target);
        self.health_dialog = None;
        if !self.auto_save() {
            self.state.select(previous);
            return;
        }
        self.status_message = None;
        self.operation_phase = None;
        self.identity_prompt = None;
        self.chrome_plus_update_prompt = None;
        self.browser_upgrade_prompt = None;
        self.refresh_local_version(target);
        self.refresh_program_identity(target);
        if target.chrome_plus_mode() == ChromePlusMode::Disabled
            && self.active_tab == DetailTab::ChromePlus
        {
            self.active_tab = DetailTab::Overview;
        }
    }

    fn show_tabs(&mut self, ui: &mut egui::Ui) {
        let target = self.state.selected_target();
        let chrome_plus_mode = target.chrome_plus_mode();
        let mut requested_tab = None;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui
                .add_sized(
                    [54.0, 24.0],
                    egui::Button::selectable(
                        self.active_tab == DetailTab::Overview,
                        localized("浏览器"),
                    ),
                )
                .clicked()
            {
                requested_tab = Some(DetailTab::Overview);
            }
            let chrome_plus = ui
                .add_enabled_ui(chrome_plus_mode != ChromePlusMode::Disabled, |ui| {
                    ui.add_sized(
                        [76.0, 24.0],
                        egui::Button::selectable(
                            self.active_tab == DetailTab::ChromePlus,
                            "Chrome++",
                        ),
                    )
                })
                .inner;
            if chrome_plus.clicked() {
                requested_tab = Some(DetailTab::ChromePlus);
            }
            if self.active_tab == DetailTab::ChromePlus {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.localized_label(
                        RichText::new(format!("当前浏览器：{}", target.display_name()))
                            .size(11.0)
                            .color(palette(ui).muted),
                    );
                });
            }
        });

        if let Some(tab) = requested_tab {
            self.active_tab = tab;
        }
    }

    fn show_tab_content(&mut self, ui: &mut egui::Ui) {
        match self.active_tab {
            DetailTab::Overview => self.show_overview(ui),
            DetailTab::Network => self.show_network(ui),
            DetailTab::ChromePlus => self.show_chrome_plus(ui),
        }
    }

    fn show_overview(&mut self, ui: &mut egui::Ui) {
        let palette = palette(ui);
        let target = self.state.selected_target();
        let spec = target.spec();
        let mut config = self.state.draft().targets[&target].clone();
        self.maybe_auto_check(target, &config);
        let detected_version = self.detected_local_version(target).cloned();
        let displayed_version = detected_version.clone();
        let missing_directory = matches!(
            self.local_versions.get(&target),
            Some(LocalVersionState::MissingDirectory(_))
        );
        let incomplete_install = matches!(
            self.local_versions.get(&target),
            Some(LocalVersionState::Incomplete(_))
        );
        let (current_version, current_hover, current_color) = match self.local_versions.get(&target)
        {
            Some(LocalVersionState::Detected(version)) => (
                version.version.clone(),
                format!(
                    "版本来源：{}",
                    localized(version_source_label(version.source))
                ),
                palette.text,
            ),
            Some(LocalVersionState::MissingDirectory(path)) => (
                localized("目录不存在"),
                format!("目录不存在：{}", path.display()),
                palette.warning,
            ),
            Some(LocalVersionState::Incomplete(path)) => (
                localized("安装不完整"),
                format!(
                    "{}：{}；{}",
                    localized("未找到浏览器程序"),
                    path.display(),
                    localized("若此前正常使用，请检查杀毒软件是否误将其隔离，建议添加目录排除项")
                ),
                palette.error,
            ),
            Some(LocalVersionState::Unavailable(error)) => {
                (localized("版本未知"), error.clone(), palette.warning)
            }
            None => (
                localized("未检测到"),
                "未检测到本地浏览器版本".to_owned(),
                palette.error,
            ),
        };
        let current_hover = if target == TargetId::Catsxp && detected_version.is_some() {
            format!(
                "{current_hover}；{}",
                localized(if self.catsxp_observation.is_some() {
                    "已核对 EXE 与核心 DLL；第五段为 Beta 修订号"
                } else {
                    "Catsxp 渠道与 Beta 修订尚未确认，将在检查更新时核对程序文件"
                })
            )
        } else {
            current_hover
        };
        let current_hover = config
            .installed_version
            .as_ref()
            .map_or(current_hover.clone(), |version| {
                format!("{current_hover}；上次安装记录：{version}")
            });
        let upstream = self.latest_check(target, &config).cloned();
        let latest_version = upstream
            .as_ref()
            .map_or_else(|| "—".to_owned(), |check| check.version.clone());
        let latest_checked = upstream.as_ref().map(|check| checked_age(check.checked_at));
        let installed_channel = detected_version.as_ref().and_then(|current| {
            let product_name = match &self.program_identity {
                ProgramIdentity::Match { product_name }
                | ProgramIdentity::Unknown { product_name } => product_name.as_str(),
                _ => "",
            };
            self.current_channel_label(target, &current.version, product_name)
        });
        let channel_mismatch =
            installed_channel.filter(|&installed| installed != config.channel.display_name());
        let relation = match (detected_version.as_ref(), upstream.as_ref()) {
            (Some(current), Some(upstream)) => {
                if target == TargetId::Catsxp
                    && self.catsxp_observation.is_none()
                    && crate::services::catsxp::base_version(&upstream.version, upstream.channel)
                        .as_deref()
                        == Some(current.version.as_str())
                {
                    VersionRelation::Unknown
                } else {
                    compare_versions(&current.version, &upstream.version)
                }
            }
            _ => VersionRelation::Unknown,
        };
        let (relation_text, relation_hover) = if missing_directory {
            (Some(("未安装", StatusTone::Neutral)), current_hover.clone())
        } else if incomplete_install {
            (Some(("无法比较", StatusTone::Error)), current_hover.clone())
        } else if upstream.is_none() {
            (
                relation_status(detected_version.is_some(), false, relation),
                current_hover.clone(),
            )
        } else if let Some(installed) = channel_mismatch {
            (
                Some(("渠道不同", StatusTone::Warning)),
                format!(
                    "当前目录已安装 {installed} 渠道（{}）；当前选择的是 {} 渠道（{latest_version}）",
                    detected_version
                        .as_ref()
                        .map_or("—", |v| v.version.as_str()),
                    config.channel.display_name()
                ),
            )
        } else {
            (
                relation_status(detected_version.is_some(), upstream.is_some(), relation),
                current_hover.clone(),
            )
        };
        let show_local_package = self.state.draft().show_local_package;
        let local_package_selected = show_local_package && config.local_package.is_some();
        let install_label = if channel_mismatch.is_some() && upstream.is_some() {
            if local_package_selected {
                format!("使用本地 {} 安装包安装", config.channel.display_name())
            } else {
                format!("使用 {} 渠道安装", config.channel.display_name())
            }
        } else if local_package_selected {
            (match relation {
                VersionRelation::Same => "使用本地包重新安装",
                VersionRelation::UpstreamNewer => "使用本地包升级",
                VersionRelation::UpstreamOlder | VersionRelation::Different => "使用本地包安装",
                VersionRelation::Unknown if incomplete_install => "使用本地包重新安装",
                VersionRelation::Unknown if displayed_version.is_some() => "使用本地包安装/升级",
                VersionRelation::Unknown => "使用本地包安装",
            })
            .to_owned()
        } else {
            (match relation {
                VersionRelation::Same => "重新下载并替换",
                VersionRelation::UpstreamNewer => "下载并升级",
                VersionRelation::UpstreamOlder | VersionRelation::Different => "下载上游版本",
                VersionRelation::Unknown if incomplete_install => "重新下载并安装",
                VersionRelation::Unknown if displayed_version.is_some() => "检查并安装/升级",
                VersionRelation::Unknown => "下载并安装",
            })
            .to_owned()
        };
        let can_start = self.operation.is_none()
            && self.startup_error.is_none()
            && !self.state.is_write_frozen()
            && self.state.draft() == self.state.saved();
        let path_valid = config.browser_root.is_some()
            && self.state.resolve_operation_paths(config.clone()).is_ok();
        let can_install = can_start && path_valid;
        let shortcut_executable = local_browser_executable(target, &config, self.state.tool_root());
        let mut requested_action = None;
        let mut requested_target = None;
        let mut create_shortcut = false;
        let mut local_package_status = None;
        let upstream_color = if upstream.is_some() {
            palette.text
        } else {
            palette.muted
        };

        // Source attribution has the lifetime of the displayed check, not the
        // shorter download-reuse cache (which installation also invalidates).
        let checked_source = self
            .checked_sources
            .get(&(target, config.channel, config.cpu_build));
        let source_provider = checked_source.map_or(spec.provider, |(provider, _)| *provider);
        let source_url = checked_source.map_or(spec.upstream_url, |(provider, source)| {
            if *provider == ProviderKind::BraveOmaha {
                spec.upstream_url
            } else {
                source.as_str()
            }
        });
        let mut changed = section(ui, "浏览器程序", |ui| {
            let release_hint = format!(
                "更新来源：{}；{}；Chrome++：{}",
                localized(provider_label(source_provider)),
                localized(if spec.display_beta {
                    "BETA，用户确认后安装"
                } else {
                    "官方发布，用户确认后安装"
                }),
                localized(chrome_plus_label(target.chrome_plus_mode()))
            );
            let mut metadata_changed = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if let Some(selected) = browser_selector(ui, target, 126.0) {
                    requested_target = Some(selected);
                }
                ui.add_space(8.0);

                let channel_label = ui.localized_label(RichText::new("渠道").color(palette.muted));
                let channel_response = if spec.channels.len() == 1 {
                    ui.localized_label(config.channel.display_name())
                } else {
                    egui::ComboBox::from_id_salt(format!("overview_channel_{}", target.sort_key()))
                        .selected_text(config.channel.display_name())
                        .width(76.0)
                        .show_ui(ui, |ui| {
                            for channel in spec.channels {
                                metadata_changed |= ui
                                    .selectable_value(
                                        &mut config.channel,
                                        *channel,
                                        channel.display_name(),
                                    )
                                    .changed();
                            }
                        })
                        .response
                };
                channel_response
                    .labelled_by(channel_label.id)
                    .localized_hover(&release_hint);
                ui.add_space(10.0);

                let build_label = ui.localized_label(RichText::new("构建").color(palette.muted));
                let build_response = if spec.cpu_builds.len() == 1 {
                    ui.localized_label(config.cpu_build.display_name())
                } else {
                    egui::ComboBox::from_id_salt(format!("overview_build_{}", target.sort_key()))
                        .selected_text(config.cpu_build.display_name())
                        .width(72.0)
                        .show_ui(ui, |ui| {
                            for cpu_build in spec.cpu_builds {
                                metadata_changed |= ui
                                    .selectable_value(
                                        &mut config.cpu_build,
                                        *cpu_build,
                                        cpu_build.display_name(),
                                    )
                                    .changed();
                            }
                        })
                        .response
                };
                let build_hint =
                    if target == TargetId::Thorium && config.cpu_build == CpuBuild::Avx512 {
                        "AVX512 构建需要 CPU 支持 AVX512"
                    } else {
                        "选择下载包对应的处理器构建"
                    };
                build_response
                    .labelled_by(build_label.id)
                    .localized_hover(build_hint);
                ui.add_space(10.0);

                ui.localized_label(RichText::new("来源").color(palette.muted));
                ui.hyperlink_to(localized(provider_label(source_provider)), source_url)
                    .on_hover_text(format!(
                        "{}\n{}\n{}",
                        release_hint,
                        localized("打开上游发布或官网页面"),
                        source_url,
                    ));
            });
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.localized_label(RichText::new("当前版本").color(palette.muted));
                ui.add(
                    egui::Label::new(
                        RichText::new(current_version)
                            .monospace()
                            .strong()
                            .color(current_color),
                    )
                    .extend(),
                )
                .localized_hover(current_hover.clone());
                ui.add_space(18.0);

                ui.localized_label(RichText::new("上游版本").color(palette.muted));
                let response = ui.add(
                    egui::Label::new(
                        RichText::new(latest_version)
                            .monospace()
                            .strong()
                            .color(upstream_color),
                    )
                    .extend(),
                );
                if let Some(age) = latest_checked.as_deref() {
                    let source = upstream.as_ref().map(|check| check.source);
                    let label = match source {
                        Some(MetadataSource::SignedManifest) => "签名发布清单",
                        Some(MetadataSource::SignedCache) => "已缓存签名快照",
                        Some(MetadataSource::Embedded) => "内置签名快照",
                        Some(MetadataSource::Official) | None => "上游版本",
                    };
                    response.on_hover_text(format!(
                        "{}；{}：{}",
                        localized(label),
                        localized(if source.is_some_and(MetadataSource::is_signed) {
                            "快照生成时间"
                        } else {
                            "检查时间"
                        }),
                        localized(age)
                    ));
                }
                if let Some((text, tone)) = relation_text {
                    status_chip(ui, text, tone).localized_hover(relation_hover);
                }
            });
            ui.add_space(4.0);
            let mut local_package_changed = false;
            let mut pick_local_package = false;
            let mut clear_local_package = false;
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(can_start, localized_button("检查更新"))
                    .clicked()
                {
                    requested_action = Some(OperationMode::Check);
                }
                if ui
                    .add_enabled(
                        can_install,
                        if relation == VersionRelation::UpstreamNewer {
                            localized_button(
                                RichText::new(&install_label)
                                    .strong()
                                    .color(palette.accent_text),
                            )
                            .fill(palette.accent_soft)
                            .stroke(Stroke::new(1.0, palette.accent))
                        } else {
                            localized_button(&install_label)
                        },
                    )
                    .clicked()
                {
                    requested_action = Some(OperationMode::Install);
                }
                if show_local_package {
                let package_label = if config.local_package.is_some() {
                    "更换当前版本包"
                } else {
                    "选择当前版本包"
                };
                let package_hint = config.local_package.as_ref().map_or_else(
                    || {
                        "仅支持本次检查到的官方发布版本，须与浏览器、渠道和构建一致。不支持导入其他版本，仍可能需要联网。"
                            .to_owned()
                    },
                    |path| format!("{}\n{}{}", localized("仅支持本次检查到的官方发布版本，须与浏览器、渠道和构建一致。不支持导入其他版本，仍可能需要联网。"), localized("当前本地安装包："), path.display()),
                );
                let package = ui
                    .localized_button(package_label)
                    .localized_hover(package_hint);
                if package.clicked() {
                    pick_local_package = true;
                }
                package.context_menu(|ui| {
                    if config.local_package.is_some()
                        && ui.localized_button("清除本地安装包").clicked()
                    {
                        clear_local_package = true;
                        ui.close();
                    }
                });
                }
            });
            if pick_local_package
                && let Some(selected) = folder_picker::pick_file(
                    &localized("选择当前版本包"),
                    config.local_package.as_deref(),
                )
            {
                config.local_package = Some(selected.clone());
                local_package_changed = true;
                local_package_status = Some(if self.state.draft().language == Language::English {
                    format!(
                        "Selected {} {} {} local package: {}",
                        target.display_name(),
                        config.channel.display_name(),
                        config.cpu_build.display_name(),
                        selected.display()
                    )
                } else {
                    format!(
                        "已选择 {} {} {} 本地安装包：{}",
                        target.display_name(),
                        config.channel.display_name(),
                        config.cpu_build.display_name(),
                        selected.display()
                    )
                });
            }
            if clear_local_package {
                config.local_package = None;
                local_package_changed = true;
                local_package_status = Some(if self.state.draft().language == Language::English {
                    "Local package cleared; the next install will download the browser package."
                        .to_owned()
                } else {
                    "已清除本地安装包；下次安装将重新下载浏览器安装包。".to_owned()
                });
            }
            metadata_changed | local_package_changed
        });
        if let Some(message) = local_package_status {
            self.status_message = Some(message);
        }

        ui.add_space(4.0);
        let (path_changed, check_configuration) = section_with_action(
            ui,
            "路径与用户数据",
            "检查配置",
            |ui| {
                let shortcut_toggle_label = if config.auto_create_shortcut {
                    "快捷方式：开"
                } else {
                    "快捷方式：关"
                };
                let browser_root_hint = browser_root_hint(target);
                let (root_changed, shortcut_response) = path_field_with_action(
                    ui,
                    "浏览器根目录",
                    &mut config.browser_root,
                    &browser_root_hint,
                    shortcut_toggle_label,
                    true,
                );
                if root_changed {
                    config.derive_paths_from_root(target);
                }
                let mut changed = root_changed;
                if let Some(response) = shortcut_response {
                    let hint = if config.auto_create_shortcut {
                        "安装后自动在浏览器根目录创建快捷方式；点击关闭"
                    } else {
                        "已关闭自动创建；点击开启"
                    };
                    if response.localized_hover(hint).clicked() {
                        config.auto_create_shortcut = !config.auto_create_shortcut;
                        changed = true;
                        create_shortcut =
                            config.auto_create_shortcut && shortcut_executable.is_some();
                    }
                }
                changed |= path_field(
                    ui,
                    "程序目录",
                    &mut config.browser_directory,
                    r"例如 .\Chrome\App",
                );
                ui.separator();
                let data_changed = path_field(
                    ui,
                    "用户数据目录",
                    &mut config.data_directory,
                    "书签、历史、Cookie、登录状态和浏览器设置所在的总目录",
                );
                if data_changed {
                    config.align_single_directory_paths(target);
                }
                changed |= data_changed;
                if target.spec().layout.data != target.spec().layout.profile {
                    changed |= path_field(
                        ui,
                        "Profile 位置",
                        &mut config.profile_directory,
                        "该浏览器发行包使用独立 Profile 位置；通常无需修改",
                    );
                }
                if target.supports_custom_cache() {
                    let cache_hint = if target.family() == BrowserFamily::Firefox {
                        "缓存总目录；留空时跟随 Profile。已安装的浏览器修改路径后，请在“检查配置”中修正。"
                    } else {
                        "缓存总目录；浏览器缓存会在此目录下按 Profile 存放。已安装的浏览器修改路径后，请在“检查配置”中修正。"
                    };
                    changed |= path_field_with_placeholder(
                        ui,
                        "缓存目录",
                        &mut config.cache_directory,
                        "留空跟随 Profile",
                        cache_hint,
                    );
                } else {
                    config.cache_directory = None;
                    readonly_field(
                        ui,
                        "缓存目录",
                        if target == TargetId::SkyKakapo {
                            "跟随 PortableData"
                        } else {
                            "跟随 Profile"
                        },
                    );
                }
                changed
            },
        );
        changed |= path_changed;
        if target == TargetId::Vivaldi {
            ui.add_space(4.0);
            ui.add(egui::Label::new(
                RichText::new("Vivaldi 官方限制：密码无法随目录直接跨机迁移，建议使用 Sync。")
                    .size(11.0)
                    .color(palette.warning),
            ).wrap()).localized_hover(
                "这是 Vivaldi 官方 Standalone 模式的限制：密码和扩展使用当前电脑用户专属的密钥加密，不能仅靠复制目录迁移。请提前开启 Vivaldi Sync 同步账号密码与扩展；网站和扩展可能仍需重新登录。",
            );
        }
        if check_configuration {
            self.open_health_dialog();
        }

        if let Some(selected) = requested_target {
            self.select_target(selected);
            return;
        }
        if create_shortcut
            && let (Some(root), Some(executable)) = (
                config
                    .browser_root
                    .as_deref()
                    .and_then(|path| resolve_preview_path(self.state.tool_root(), path)),
                shortcut_executable.as_deref(),
            )
        {
            self.status_message = Some(
                match self.state.create_target_shortcut(target, &root, executable) {
                    Ok(path) => format!("快捷方式已创建：{}", path.display()),
                    Err(error) => format!("创建快捷方式失败：{error}"),
                },
            );
        }
        if changed {
            self.update_target_config(target, config);
        }
        if let Some(mode) = requested_action {
            if mode == OperationMode::Install {
                self.request_install_action();
            } else {
                self.start_operation(mode, false);
            }
        }
    }

    pub(super) fn update_target_config(
        &mut self,
        target: TargetId,
        config: crate::domain::settings::TargetConfig,
    ) -> bool {
        if self.state.is_write_frozen() || self.self_update.blocks_forms() {
            return false;
        }
        if self.state.has_pending_chromeplus() && !self.auto_save() {
            return false;
        }
        let program_path_changed =
            self.state
                .draft()
                .targets
                .get(&target)
                .is_some_and(|previous| {
                    previous.browser_root != config.browser_root
                        || previous.browser_directory != config.browser_directory
                });
        self.status_message = None;
        self.operation_phase = None;
        self.state.update_draft(|settings| {
            settings.targets.insert(target, config);
        });
        self.refresh_program_identity(target);
        if program_path_changed {
            self.local_versions.remove(&target);
            self.chrome_plus_versions.remove(&target);
            self.chrome_plus_ini_loaded.remove(&target);
        }
        self.auto_save()
    }

    fn show_footer(&mut self, ui: &mut egui::Ui) {
        let palette = palette(ui);
        let frozen = self.state.is_write_frozen();
        let operation_active = self.operation.is_some();
        let current_theme = self.state.draft().theme;
        let current_language = self.state.draft().language;
        let available_app_update = self
            .available_app_update
            .as_ref()
            .map(|release| release.version.clone());
        let self_update_active = self.self_update.is_job_active();
        let signed_update_version = self.self_update.available_version();
        let signed_update_enabled = self.signed_update_can_start();
        let signed_update_status = self.self_update.progress_status();
        let self_update_controls_enabled = !frozen && !self.self_update.blocks_forms();
        let self_update_downloading =
            self.self_update.phase() == self_update::SignedUpdatePhase::Preparing;
        let self_update_cancel_enabled = self.self_update.can_request_cancel();
        let settings_click_allowed = !self.self_update.blocks_forms();
        let mut request_signed_update = false;
        let mut cancel_signed_update = false;
        let mut requested_theme = None;
        let mut requested_language = None;
        let mut requested_tab = None;
        let error = self
            .startup_error
            .as_deref()
            .map(|error| format!("配置加载失败：{error}"))
            .or_else(|| {
                self.state
                    .last_error()
                    .map(|error| format!("保存失败：{error}"))
            });
        let identity_warning =
            identity_warning(&self.program_identity, self.state.selected_target());
        let status = if frozen {
            Some((
                "更新准备中：配置已保存，写入已暂停".to_owned(),
                palette.accent,
            ))
        } else if let Some(error) = &error {
            Some((error.clone(), palette.error))
        } else if let Some(text) = signed_update_status {
            Some((text.to_owned(), palette.accent))
        } else if let Some(warning) = &identity_warning {
            Some((warning.clone(), palette.warning))
        } else if operation_active && self.close_after_operation {
            self.status_message
                .as_ref()
                .map(|message| (message.clone(), palette.muted))
        } else if operation_active {
            self.operation_phase
                .as_ref()
                .map(|phase| (operation_status(phase), palette.muted))
        } else if let Some(message) = &self.status_message {
            Some((message.clone(), palette.muted))
        } else if let Some(OperationPhase::Failed { message }) = self.operation_phase.as_ref() {
            Some((message.clone(), palette.error))
        } else {
            None
        };
        let mut cancel_operation = false;

        egui::Panel::bottom("footer")
            .frame(
                Frame::new()
                    .fill(palette.panel)
                    .inner_margin(Margin::symmetric(10, 7))
                    .stroke(Stroke::new(1.0, palette.border)),
            )
            .show(ui, |ui| {
                if let Some(phase) = self.operation_phase.as_ref()
                    && operation_active
                    && let Some((downloaded, total)) = operation_progress(phase)
                {
                    let fraction = total
                        .filter(|total| *total > 0)
                        .map_or(0.0, |total| downloaded as f32 / total as f32);
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .desired_width(ui.available_width())
                            .show_percentage(),
                    );
                    ui.add_space(3.0);
                } else if self_update_active {
                    ui.add(
                        egui::ProgressBar::new(0.0)
                            .animate(true)
                            .desired_width(ui.available_width()),
                    );
                    ui.add_space(3.0);
                }
                egui::Sides::new()
                    .height(24.0)
                    .spacing(8.0)
                    .shrink_left()
                    .truncate()
                    .show(
                        ui,
                        |ui| {
                            ui.localized_label(
                                RichText::new(if frozen {
                                    "自动保存已暂停"
                                } else {
                                    "自动保存已开启"
                                })
                                .size(11.0)
                                .color(palette.muted),
                            );
                            if let Some((text, color)) = &status {
                                ui.separator();
                                let display_text = localized(text);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(display_text).size(11.5).color(*color),
                                    )
                                    .show_tooltip_when_elided(false)
                                    .truncate(),
                                )
                                .localized_hover(text);
                            }
                        },
                        |ui| {
                            let version_label = available_app_update.as_ref().map_or_else(
                                || format!("ver {}", env!("CARGO_PKG_VERSION")),
                                |_latest| format!("ver {} ↑", env!("CARGO_PKG_VERSION")),
                            );
                            let version_hover = available_app_update.as_ref().map_or_else(
                                || localized("查看发布站点"),
                                |latest| {
                                    if current_language == Language::English {
                                        format!("Browser Harbor {latest} is available; choose a release site")
                                    } else {
                                        format!("发现 Browser Harbor 新版 {latest}；点击选择发布站点")
                                    }
                                },
                            );
                            let mut version_button = egui::Button::new(
                                RichText::new(version_label.clone())
                                    .size(10.5)
                                    .color(if available_app_update.is_some() {
                                        palette.accent
                                    } else {
                                        palette.muted
                                    })
                                    .strong(),
                            )
                            .min_size(egui::vec2(0.0, 24.0));
                            if available_app_update.is_some() {
                                version_button = version_button
                                    .fill(palette.accent_soft)
                                    .stroke(Stroke::new(1.0, palette.accent));
                            } else {
                                version_button = version_button.frame(false);
                            }
                            let version_response = ui.add(version_button);
                            egui::Popup::menu(&version_response).gap(-4.0).show(|ui| {
                                ui.set_min_width(128.0);
                                if let Some(version) = signed_update_version.as_ref()
                                    && self_update::show_signed_update_menu_item(
                                        ui,
                                        version,
                                        signed_update_enabled,
                                    )
                                {
                                    request_signed_update = true;
                                }
                                if signed_update_version.is_some() {
                                    ui.add_space(2.0);
                                    ui.separator();
                                }
                                ui.horizontal(|ui| {
                                    for site in [ReleaseSite::GitHub, ReleaseSite::Gitee] {
                                        if release_site_button(
                                            ui,
                                            site,
                                            current_language,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            ui.ctx().open_url(egui::OpenUrl::new_tab(site.url()));
                                            ui.close();
                                        }
                                    }
                                });
                            });
                            version_response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::Button,
                                    true,
                                        version_label.clone(),
                                )
                            });
                            version_response.on_hover_text(version_hover);
                            ui.add_space(5.0);

                            ui.add_enabled_ui(self_update_controls_enabled, |ui| {
                                let language_menu =
                                    egui::containers::menu::MenuButton::from_button(
                                        localized_button(if current_language == Language::English {
                                            "EN"
                                        } else {
                                            "中"
                                        })
                                        .min_size(egui::vec2(34.0, 24.0)),
                                    );
                                let (language, _) = language_menu.ui(ui, |ui| {
                                    for (language, label) in [
                                        (Language::Chinese, "中文"),
                                        (Language::English, "English"),
                                    ] {
                                        if ui
                                            .selectable_label(language == current_language, label)
                                            .clicked()
                                        {
                                            requested_language = Some(language);
                                            ui.close();
                                        }
                                    }
                                });
                                language.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::Role::Button,
                                        true,
                                        format!(
                                            "{}: {}",
                                            localized("界面语言"),
                                            if current_language == Language::English {
                                                "English"
                                            } else {
                                                "中文"
                                            }
                                        ),
                                    )
                                });
                                language.localized_hover("切换界面语言");
                            });

                            ui.add_enabled_ui(self_update_controls_enabled, |ui| {
                                let theme = ui
                                    .menu_button("   ", |ui| {
                                        ui.horizontal(|ui| {
                                            for theme in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark]
                                            {
                                                if theme_icon_button(ui, theme, theme == current_theme)
                                                    .clicked()
                                                {
                                                    requested_theme = Some(theme);
                                                    ui.close();
                                                }
                                            }
                                        });
                                    })
                                    .response;
                                let visuals = ui.style().interact(&theme);
                                paint_theme_icon(
                                    ui.painter(),
                                    current_theme,
                                    theme.rect.left_center() + egui::vec2(13.0, 0.0),
                                    6.5,
                                    if theme.hovered() {
                                        palette.accent_text
                                    } else {
                                        palette.text
                                    },
                                    visuals.weak_bg_fill,
                                );
                                theme.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::Role::Button,
                                        true,
                                        localized(format!(
                                            "外观：{}",
                                            localized(theme_label(current_theme))
                                        )),
                                    )
                                });
                                theme.localized_hover(format!(
                                    "外观：{}（点击切换）",
                                    localized(theme_label(current_theme))
                                ));
                            });

                            let network =
                                ui.add_sized([30.0, 24.0], localized_button("").frame(false));
                            let network_active = self.active_tab == DetailTab::Network;
                            let network_background = if network_active {
                                palette.accent_soft
                            } else if network.hovered() || network.has_focus() {
                                palette.hover
                            } else {
                                ui.visuals().window_fill
                            };
                            ui.painter().rect_filled(
                                network.rect,
                                CornerRadius::same(5),
                                network_background,
                            );
                            if network_active || network.has_focus() {
                                ui.painter().rect_stroke(
                                    network.rect,
                                    CornerRadius::same(5),
                                    Stroke::new(1.0, palette.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            paint_settings_icon(
                                ui.painter(),
                                network.rect.center(),
                                if network.hovered() || network_active {
                                    palette.accent_text
                                } else {
                                    palette.text
                                },
                            );
                            network.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::Role::Button,
                                    true,
                                    network_active,
                                    localized("全局设置"),
                                )
                            });
                            if network
                                .localized_hover(if network_active {
                                    "再次点击返回浏览器设置"
                                } else {
                                    "全局设置：下载加速、代理、超时与缓存清理"
                                })
                                .clicked()
                                && settings_click_allowed
                            {
                                requested_tab = Some(if network_active {
                                    DetailTab::Overview
                                } else {
                                    DetailTab::Network
                                });
                            }

                            if operation_active {
                                let cancelable = self
                                    .operation_phase
                                    .as_ref()
                                    .is_some_and(operation_cancelable);
                                cancel_operation = ui
                                    .add_enabled(
                                        cancelable,
                                        localized_button("取消任务")
                                            .fill(palette.control)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .min_size(egui::vec2(82.0, 26.0)),
                                    )
                                    .clicked();
                            } else if self_update_downloading {
                                cancel_signed_update = ui
                                    .add_enabled(
                                        self_update_cancel_enabled,
                                        localized_button("取消更新")
                                            .fill(palette.control)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .min_size(egui::vec2(82.0, 26.0)),
                                    )
                                    .clicked();
                            }
                        },
                    );
            });

        if cancel_operation && let Some(operation) = &self.operation {
            operation.cancel();
        }
        if request_signed_update {
            self.request_signed_app_update();
        }
        if cancel_signed_update {
            self.cancel_signed_update_download();
        }
        if !frozen && let Some(theme) = requested_theme {
            self.state.update_draft(|settings| settings.theme = theme);
            apply_theme_preference(ui.ctx(), theme);
            ui.ctx().request_repaint();
            self.operation_phase = None;
            if self.auto_save() {
                self.status_message = None;
            }
        }
        if !frozen && let Some(language) = requested_language {
            self.state
                .update_draft(|settings| settings.language = language);
            set_language(language);
            ui.ctx().request_repaint();
            self.operation_phase = None;
            if self.auto_save() {
                self.status_message = None;
            }
        }
        if let Some(tab) = requested_tab {
            self.active_tab = tab;
        }
    }
}

impl eframe::App for BrowserHarborApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        set_language(self.state.draft().language);
        self.maybe_check_app_update();
        self.maybe_check_signed_app_update();
        self.poll_app_update();
        self.poll_signed_update_check();
        self.poll_operation();
        self.poll_channel_observation();
        self.poll_signed_update_job(ui.ctx());
        self.handle_window_close(ui.ctx());
        let window_position = frame.winit_window().and_then(|window| {
            let position = window.outer_position().ok()?;
            let position = position.to_logical::<f32>(window.scale_factor());
            Some(WindowPosition {
                x: position.x.round() as i32,
                y: position.y.round() as i32,
            })
        });
        self.track_window_position(ui.ctx(), window_position);
        if self.operation.is_some()
            || self.channel_receiver.is_some()
            || self.signed_update_needs_polling()
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        let palette = palette(ui);
        self.show_footer(ui);

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(palette.canvas)
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                if self.startup_error.is_some() {
                    ui.horizontal(|ui| {
                        if ui.localized_button("打开配置目录").clicked()
                            && let Some(parent) = self.state.config_path().parent()
                            && let Err(error) = std::process::Command::new("explorer.exe")
                                .arg(parent)
                                .spawn()
                        {
                            self.status_message =
                                Some(format!("{}：{error}", localized("打开配置目录失败")));
                        }
                        if ui.localized_button("备份后重建管理器配置").clicked() {
                            self.rebuilding_config = true;
                        }
                        if ui.localized_button("复制诊断详情").clicked()
                            && let Some(error) = &self.startup_error
                        {
                            ui.ctx().copy_text(error.clone());
                        }
                    });
                }
                let forms_enabled = self.operation.is_none()
                    && !self.state.is_write_frozen()
                    && !self.self_update.blocks_forms();
                ui.add_enabled_ui(forms_enabled, |ui| {
                    if self.active_tab != DetailTab::Network {
                        self.show_tabs(ui);
                        ui.add_space(3.0);
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("settings")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            self.show_tab_content(ui);
                        });
                });
            });
        dialogs::show_dialogs(self, ui.ctx());
    }

    fn on_exit(&mut self) {
        if self.state.is_write_frozen() {
            return;
        }
        self.flush_window_position();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusTone {
    Neutral,
    Info,
    Success,
    Warning,
    Error,
}

fn health_state_label(state: HealthState) -> &'static str {
    match state {
        HealthState::NotInstalled => "未安装",
        HealthState::Healthy => "正常",
        HealthState::Warning => "有警告",
        HealthState::Error => "有错误",
    }
}

fn health_state_color(state: HealthState, palette: ThemePalette) -> Color32 {
    match state {
        HealthState::NotInstalled => palette.muted,
        HealthState::Healthy => palette.success,
        HealthState::Warning => palette.warning,
        HealthState::Error => palette.error,
    }
}

fn health_aspect_label(aspect: HealthAspect) -> &'static str {
    match aspect {
        HealthAspect::BrowserRoot => "浏览器根目录",
        HealthAspect::Program => "程序",
        HealthAspect::Version => "版本",
        HealthAspect::Runtime => "便携运行时",
        HealthAspect::Data => "用户数据目录",
        HealthAspect::Profile => "Profile 位置",
        HealthAspect::Cache => "缓存目录",
        HealthAspect::PortableConfig => "便携配置",
    }
}

fn theme_icon_button(ui: &mut egui::Ui, theme: ThemeMode, selected: bool) -> egui::Response {
    let response = ui.add_sized([28.0, 25.0], localized_button("").frame(false));
    let palette = palette(ui);
    let visuals = ui.style().interact(&response);
    let background = if selected {
        palette.accent_soft
    } else if response.hovered() || response.has_focus() {
        palette.hover
    } else {
        ui.visuals().window_fill
    };
    ui.painter()
        .rect_filled(response.rect, CornerRadius::same(5), background);
    if selected || response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            CornerRadius::same(5),
            Stroke::new(1.0, palette.accent),
            egui::StrokeKind::Inside,
        );
    }
    let color = if selected {
        palette.accent_text
    } else if response.hovered() {
        palette.text
    } else {
        visuals.fg_stroke.color
    };
    paint_theme_icon(
        ui.painter(),
        theme,
        response.rect.center(),
        6.5,
        color,
        background,
    );
    let label = theme_label(theme);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
    response.localized_hover(label)
}

fn paint_settings_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let stroke = Stroke::new(1.2, color);
    for (offset, knob) in [(-5.0, -2.2), (0.0, 2.2), (5.0, -2.2)] {
        let y = center.y + offset;
        painter.line_segment(
            [egui::pos2(center.x - 6.0, y), egui::pos2(center.x + 6.0, y)],
            stroke,
        );
        painter.circle_filled(egui::pos2(center.x + knob, y), 2.0, color);
    }
}

pub(super) fn paint_refresh_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let stroke = Stroke::new(1.25, color);
    let radius = 5.5;
    let start = -0.65 * std::f32::consts::PI;
    let sweep = 1.72 * std::f32::consts::PI;
    let points = (0..=22)
        .map(|index| {
            let angle = start + sweep * index as f32 / 22.0;
            center + egui::vec2(angle.cos(), angle.sin()) * radius
        })
        .collect();
    painter.add(egui::Shape::line(points, stroke));

    let end = start + sweep;
    let tip = center + egui::vec2(end.cos(), end.sin()) * radius;
    let tangent = egui::vec2(-end.sin(), end.cos());
    let radial = egui::vec2(end.cos(), end.sin());
    let back = tip - tangent * 3.4;
    painter.line_segment([tip, back + radial * 2.1], stroke);
    painter.line_segment([tip, back - radial * 2.1], stroke);
}

pub(super) fn paint_update_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let stroke = Stroke::new(1.3, color);
    painter.line_segment(
        [
            center + egui::vec2(0.0, -6.0),
            center + egui::vec2(0.0, 3.5),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-3.5, 0.0),
            center + egui::vec2(0.0, 3.5),
        ],
        stroke,
    );
    painter.line_segment(
        [center + egui::vec2(3.5, 0.0), center + egui::vec2(0.0, 3.5)],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-6.0, 6.0),
            center + egui::vec2(6.0, 6.0),
        ],
        stroke,
    );
}

#[derive(Clone, Copy)]
enum ReleaseSite {
    GitHub,
    Gitee,
}

impl ReleaseSite {
    fn label(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::Gitee => "Gitee",
        }
    }

    fn url(self) -> &'static str {
        match self {
            Self::GitHub => RELEASES_URL,
            Self::Gitee => GITEE_RELEASES_URL,
        }
    }
}

fn release_site_button(
    ui: &mut egui::Ui,
    site: ReleaseSite,
    language: Language,
    palette: ThemePalette,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(60.0, 24.0), egui::Sense::click());
    let active = response.hovered() || response.has_focus();
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(6),
        if active {
            palette.hover
        } else {
            ui.visuals().window_fill
        },
    );
    if active {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, palette.accent),
            egui::StrokeKind::Inside,
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        site.label(),
        FontId::new(10.5, FontFamily::Proportional),
        if active {
            palette.accent_text
        } else {
            palette.text
        },
    );

    let accessible = if language == Language::English {
        format!("{} Releases", site.label())
    } else {
        format!("{} 发布页", site.label())
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, accessible.clone()));
    response.on_hover_text(accessible)
}

fn browser_selector(ui: &mut egui::Ui, selected: TargetId, width: f32) -> Option<TargetId> {
    let palette = palette(ui);
    let mut requested = None;
    let label = ui.localized_label(RichText::new("浏览器").color(palette.muted));
    egui::ComboBox::from_id_salt("browser_target")
        .selected_text(selected.display_name())
        .width(width)
        .height(260.0)
        .show_ui(ui, |ui| {
            ui.set_min_width(350.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.columns(BrowserFamily::ALL.len(), |columns| {
                for (column, family) in columns.iter_mut().zip(BrowserFamily::ALL) {
                    column.label(
                        RichText::new(family_label(family))
                            .size(10.5)
                            .color(palette.muted),
                    );
                    for target in TargetId::ALL
                        .into_iter()
                        .filter(|target| target.family() == family)
                    {
                        let response = column
                            .push_id(target.sort_key(), |ui| {
                                ui.selectable_label(target == selected, target.display_name())
                            })
                            .inner;
                        if response.clicked() {
                            requested = Some(target);
                        }
                    }
                }
            });
        })
        .response
        .labelled_by(label.id);
    requested
}

fn paint_theme_icon(
    painter: &egui::Painter,
    theme: ThemeMode,
    center: egui::Pos2,
    radius: f32,
    color: Color32,
    background: Color32,
) {
    let stroke = Stroke::new(1.35, color);
    match theme {
        ThemeMode::System => {
            let mut points = Vec::with_capacity(14);
            for index in 0..=12 {
                let angle =
                    -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * index as f32 / 12.0;
                points.push(center + egui::vec2(angle.cos(), angle.sin()) * radius);
            }
            points.push(center);
            painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
            painter.circle_stroke(center, radius, stroke);
        }
        ThemeMode::Light => {
            painter.circle_stroke(center, radius * 0.42, stroke);
            for index in 0..8 {
                let angle = std::f32::consts::FRAC_PI_4 * index as f32;
                let direction = egui::vec2(angle.cos(), angle.sin());
                painter.line_segment(
                    [
                        center + direction * radius * 0.70,
                        center + direction * radius * 1.08,
                    ],
                    stroke,
                );
            }
        }
        ThemeMode::Dark => {
            painter.circle_filled(center, radius, color);
            painter.circle_filled(
                center + egui::vec2(radius * 0.48, -radius * 0.28),
                radius * 0.88,
                background,
            );
        }
    }
}

fn relation_status(
    has_local: bool,
    has_upstream: bool,
    relation: VersionRelation,
) -> Option<(&'static str, StatusTone)> {
    match (has_local, has_upstream) {
        (false, _) => Some(("无法比较", StatusTone::Error)),
        (true, false) => Some(("尚未检查上游版本", StatusTone::Neutral)),
        (true, true) => Some(match relation {
            VersionRelation::Same => ("与上游版本相同", StatusTone::Success),
            VersionRelation::UpstreamNewer => ("上游有新版本", StatusTone::Info),
            VersionRelation::UpstreamOlder => ("本地版本较新", StatusTone::Info),
            VersionRelation::Different => ("上游版本不同", StatusTone::Warning),
            VersionRelation::Unknown => ("版本无法可靠比较", StatusTone::Warning),
        }),
    }
}

fn status_chip(ui: &mut egui::Ui, text: &str, tone: StatusTone) -> egui::Response {
    let palette = palette(ui);
    let (foreground, background) = match tone {
        StatusTone::Neutral => (palette.muted, palette.control),
        StatusTone::Info => (palette.accent_text, palette.accent_soft),
        StatusTone::Success => (palette.success, palette.success_soft),
        StatusTone::Warning => (palette.warning, palette.warning_soft),
        StatusTone::Error => (palette.error, palette.error_soft),
    };
    let border =
        Color32::from_rgba_unmultiplied(foreground.r(), foreground.g(), foreground.b(), 90);
    Frame::new()
        .fill(background)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).size(10.5).strong().color(foreground))
                    .extend(),
            )
        })
        .inner
}

fn family_label(family: BrowserFamily) -> &'static str {
    match family {
        BrowserFamily::Chromium => "Chromium 系",
        BrowserFamily::Firefox => "Firefox 系",
    }
}

fn version_source_label(source: VersionSource) -> &'static str {
    match source {
        VersionSource::ExecutableResource => "程序版本资源",
        VersionSource::ExecutableFileVersion => "程序文件版本",
        VersionSource::BraveProductVersion => "Brave 产品版本",
        VersionSource::ApplicationIni => "application.ini",
        VersionSource::InstallReceipt => "上次安装记录",
    }
}

fn chrome_plus_label(mode: ChromePlusMode) -> &'static str {
    match mode {
        ChromePlusMode::Full => "完整集成",
        ChromePlusMode::DataOnly => "实验性 DataOnly",
        ChromePlusMode::Disabled => "不使用",
    }
}

pub(super) fn chrome_plus_update_button_label(
    current: Option<&str>,
    latest: Option<&str>,
) -> String {
    match (current, latest) {
        (Some(current), Some(latest))
            if compare_versions(current, latest) == VersionRelation::Same =>
        {
            "已最新".to_owned()
        }
        (Some(current), Some(latest))
            if compare_versions(current, latest) == VersionRelation::UpstreamNewer =>
        {
            "可更新".to_owned()
        }
        _ => "检查更新".to_owned(),
    }
}

pub(super) fn chrome_plus_running_message(
    language: Language,
    target: TargetId,
    count: usize,
) -> String {
    let name = target.display_name();
    match language {
        Language::Chinese => {
            format!("检测到 {count} 个 {name} 进程；请手工关闭所有 {name} 实例后再更新 Chrome++")
        }
        Language::English => format!(
            "Detected {count} running {name} process(es); close every {name} instance manually before updating Chrome++"
        ),
    }
}

pub(super) fn chrome_plus_update_action_label(language: Language, latest: &str) -> String {
    match language {
        Language::Chinese => format!("更新 Chrome++ 到 {latest}"),
        Language::English => format!("Update Chrome++ to {latest}"),
    }
}

pub(super) fn chrome_plus_update_hover(language: Language, current: &str, latest: &str) -> String {
    match language {
        Language::Chinese => {
            format!(
                "发现 {current} → {latest}；点击后才会下载并替换，完成后版本才会变化；请先手工关闭所有当前浏览器实例"
            )
        }
        Language::English => format!(
            "Found {current} → {latest}; the version changes only after the confirmed download and replacement finishes. Close every instance of the current browser first"
        ),
    }
}

fn identity_warning(identity: &ProgramIdentity, target: TargetId) -> Option<String> {
    let ProgramIdentity::Mismatch {
        actual,
        product_name,
    } = identity
    else {
        return None;
    };
    Some(format!(
        "目录中的程序是 {}（{product_name}），当前目标是 {}；安装前会再次确认",
        actual.display_name(),
        target.display_name()
    ))
}

fn installed_channel_label(
    target: TargetId,
    version: &str,
    product_name: &str,
) -> Option<&'static str> {
    let product = product_name.to_ascii_lowercase();
    let version = version.to_ascii_lowercase();
    match target {
        // Generic Chromium ProductName resources are shared by multiple channels.
        // Absence of a channel suffix is not evidence of a Stable installation.
        TargetId::Chrome if product.contains("chrome") => {
            if product.contains("canary") {
                Some("Canary")
            } else if product.contains("dev") {
                Some("Dev")
            } else if product.contains("beta") {
                Some("Beta")
            } else if product.contains("stable") {
                Some("Stable")
            } else {
                None
            }
        }
        TargetId::Brave if product.contains("brave") => {
            if product.contains("nightly") {
                Some("Nightly")
            } else if product.contains("dev") {
                Some("Dev")
            } else if product.contains("beta") {
                Some("Beta")
            } else if product.contains("stable") {
                Some("Stable")
            } else {
                None
            }
        }
        TargetId::Firefox => Some(if version.contains("esr") {
            "ESR"
        } else if version.contains('b') {
            "Beta"
        } else {
            "Stable"
        }),
        TargetId::Iceweasel => Some(if version.contains("esr") {
            "ESR"
        } else {
            "Release"
        }),
        _ => None,
    }
}

fn provider_label(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::ChromeOmaha => "Google Omaha",
        ProviderKind::BraveOmaha => "Brave Omaha",
        ProviderKind::Mozilla => "Mozilla 官方",
        ProviderKind::GitHubRelease => "GitHub Release",
        ProviderKind::LibreWolf => "LibreWolf 官方",
        ProviderKind::Catsxp => "Catsxp 官方",
        ProviderKind::SkyKakapo => "SkyKakapo 官方",
        ProviderKind::Turbo => "Turbo 官方",
        ProviderKind::Vivaldi => "Vivaldi 官方",
    }
}

pub(super) fn chrome_plus_ini_path(
    target: TargetId,
    config: &crate::domain::settings::TargetConfig,
    tool_root: &std::path::Path,
) -> Option<PathBuf> {
    chrome_plus_program_directory(target, config, tool_root).and_then(|program| {
        let ini = program.join("chrome++.ini");
        ini.is_file().then_some(ini)
    })
}

pub(super) fn chrome_plus_program_directory(
    target: TargetId,
    config: &crate::domain::settings::TargetConfig,
    tool_root: &std::path::Path,
) -> Option<PathBuf> {
    let configured = config
        .browser_directory
        .as_deref()
        .and_then(|path| resolve_preview_path(tool_root, path))
        .or_else(|| {
            config
                .browser_root
                .as_deref()
                .and_then(|root| resolve_preview_path(tool_root, root))
                .and_then(|root| {
                    target
                        .spec()
                        .layout
                        .program
                        .map(|program| root.join(program))
                })
        })?;
    locate_executable(target, &configured)
        .ok()
        .and_then(|executable| executable.parent().map(Path::to_path_buf))
}

fn local_browser_executable(
    target: TargetId,
    config: &crate::domain::settings::TargetConfig,
    tool_root: &Path,
) -> Option<PathBuf> {
    let program = config
        .browser_directory
        .as_deref()
        .and_then(|path| resolve_preview_path(tool_root, path))
        .or_else(|| {
            config
                .browser_root
                .as_deref()
                .and_then(|root| resolve_preview_path(tool_root, root))
                .map(|root| root.join("App"))
        })?;
    locate_executable(target, &program).ok()
}

pub(super) fn resolve_preview_path(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else if path.has_root() {
        None
    } else {
        Some(root.join(path))
    }
}

fn operation_status(phase: &OperationPhase) -> String {
    match phase {
        OperationPhase::ChannelIdentified { .. } => "已核对安装渠道".to_owned(),
        OperationPhase::CatsxpIdentified { .. } => "已核对 Catsxp 程序文件".to_owned(),
        OperationPhase::ChannelMismatch { .. } => {
            "现有安装渠道与当前选择不一致，等待确认".to_owned()
        }
        OperationPhase::Preparing => "正在准备任务…".to_owned(),
        OperationPhase::Resolving => "正在检查官方发布…".to_owned(),
        OperationPhase::Notice(message) => message.clone(),
        OperationPhase::Downloading {
            resource,
            downloaded,
            total,
        } => match total {
            Some(total) => format!(
                "正在下载 {resource}：{} / {}",
                format_bytes(*downloaded),
                format_bytes(*total)
            ),
            None => format!("正在下载 {resource}：{}", format_bytes(*downloaded)),
        },
        OperationPhase::Verifying => "正在校验下载文件…".to_owned(),
        OperationPhase::Extracting => "正在解压…".to_owned(),
        OperationPhase::Installing => "正在替换程序目录…".to_owned(),
        OperationPhase::Checked { check, .. } => format!("检查完成：{}", check.version),
        OperationPhase::SameVersion {
            current_version,
            upstream,
            ..
        } => format!(
            "本地版本 {current_version} 与上游 {} 相同，等待确认",
            upstream.version
        ),
        OperationPhase::Installed { receipt } => format!("已安装 {}", receipt.version),
        OperationPhase::ChromePlusChecked { latest_version, .. } => {
            format!("Chrome++ 检查完成：{latest_version}")
        }
        OperationPhase::ChromePlusInstalled { version } => {
            format!("Chrome++ 已更新到 {version}")
        }
        OperationPhase::MetadataRefreshed { generated_at } => {
            format!("校验信息已更新（{}）", checked_age(*generated_at))
        }
        OperationPhase::Cancelled => "任务已取消".to_owned(),
        OperationPhase::Failed { message } => message.clone(),
    }
}

fn operation_progress(phase: &OperationPhase) -> Option<(u64, Option<u64>)> {
    match phase {
        OperationPhase::Downloading {
            downloaded, total, ..
        } => Some((*downloaded, *total)),
        _ => None,
    }
}

fn operation_cancelable(phase: &OperationPhase) -> bool {
    matches!(
        phase,
        OperationPhase::Preparing
            | OperationPhase::CatsxpIdentified { .. }
            | OperationPhase::ChannelIdentified { .. }
            | OperationPhase::Resolving
            | OperationPhase::Notice(_)
            | OperationPhase::Downloading { .. }
    )
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn checked_age(checked_at: u64) -> String {
    let now = unix_timestamp();
    let seconds = now.saturating_sub(checked_at);
    match seconds {
        0..=10 => "刚刚".to_owned(),
        11..=59 => "不足 1 分钟前".to_owned(),
        60..=3599 => format!("{} 分钟前", seconds / 60),
        3600..=86_399 => format!("{} 小时前", seconds / 3600),
        _ => format!("{} 天前", seconds / 86_400),
    }
}

pub(super) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub(super) fn section<R>(
    ui: &mut egui::Ui,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let palette = palette(ui);
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.localized_label(RichText::new(title).size(12.0).strong().color(palette.text));
            ui.add_space(1.0);
            add_contents(ui)
        })
        .inner
}

pub(super) fn section_with_header<R>(
    ui: &mut egui::Ui,
    title: &str,
    add_header: impl FnOnce(&mut egui::Ui),
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let palette = palette(ui);
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.localized_label(RichText::new(title).size(12.0).strong().color(palette.text));
                ui.with_layout(Layout::right_to_left(Align::Center), add_header);
            });
            ui.add_space(1.0);
            add_contents(ui)
        })
        .inner
}

fn section_with_action<R>(
    ui: &mut egui::Ui,
    title: &str,
    action: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> (R, bool) {
    let palette = palette(ui);
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut clicked = false;
            ui.horizontal(|ui| {
                ui.localized_label(RichText::new(title).size(12.0).strong().color(palette.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    clicked = ui.small_button(localized(action)).clicked();
                });
            });
            ui.add_space(1.0);
            (add_contents(ui), clicked)
        })
        .inner
}

pub(super) fn metadata_label(ui: &mut egui::Ui, text: &str, width: f32) -> egui::Response {
    ui.allocate_ui_with_layout(
        egui::vec2(width, 18.0),
        Layout::left_to_right(Align::Center),
        |ui| ui.localized_label(RichText::new(text).color(palette(ui).muted)),
    )
    .inner
}

pub(super) fn field_label(ui: &mut egui::Ui, text: &str, width: f32) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 24.0), egui::Sense::hover());
    let mut label_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    label_ui.add(
        egui::Label::new(RichText::new(text).color(palette(&label_ui).text))
            .truncate()
            .halign(Align::LEFT),
    )
}

fn path_field(ui: &mut egui::Ui, label: &str, path: &mut Option<PathBuf>, hint: &str) -> bool {
    path_field_impl(
        ui,
        label,
        path,
        hint,
        hint,
        folder_picker::pick_folder,
        None,
    )
    .0
}

fn browser_root_hint(target: TargetId) -> String {
    let name = target.display_name();
    format!(r"例如 .\{name} 或 D:\Tools\Browser\{name}")
}

fn path_field_with_placeholder(
    ui: &mut egui::Ui,
    label: &str,
    path: &mut Option<PathBuf>,
    placeholder: &str,
    hint: &str,
) -> bool {
    path_field_impl(
        ui,
        label,
        path,
        placeholder,
        hint,
        folder_picker::pick_folder,
        None,
    )
    .0
}

fn create_auto_shortcut(
    target: TargetId,
    enabled: bool,
    browser_root: &Path,
    program_directory: &Path,
) -> Result<Option<PathBuf>, String> {
    if !enabled {
        return Ok(None);
    }
    let executable =
        locate_executable(target, program_directory).map_err(|error| error.to_string())?;
    create_browser_shortcut(browser_root, target.display_name(), &executable)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn path_field_with_action(
    ui: &mut egui::Ui,
    label: &str,
    path: &mut Option<PathBuf>,
    hint: &str,
    action: &str,
    action_enabled: bool,
) -> (bool, Option<egui::Response>) {
    path_field_impl(
        ui,
        label,
        path,
        hint,
        hint,
        folder_picker::pick_folder,
        Some((action, action_enabled)),
    )
}

fn path_field_impl(
    ui: &mut egui::Ui,
    label: &str,
    path: &mut Option<PathBuf>,
    placeholder: &str,
    hint: &str,
    picker: fn(&str, Option<&Path>) -> Option<PathBuf>,
    action: Option<(&str, bool)>,
) -> (bool, Option<egui::Response>) {
    let mut text = path
        .as_ref()
        .map_or_else(String::new, |path| path.display().to_string());
    let mut changed = false;
    let action_response = ui.horizontal(|ui| {
        let field_label =
            field_label(ui, label, FIELD_LABEL_WIDTH).localized_hover(localized(hint));
        let action_width = action.map_or(0.0, |_| 104.0 + ui.spacing().item_spacing.x);
        let text_width = (ui.available_width() - action_width).max(100.0);
        let response = ui
            .add_sized(
                [text_width, 24.0],
                egui::TextEdit::singleline(&mut text)
                    .hint_text(localized(placeholder))
                    .margin(Margin {
                        left: 4,
                        right: 30,
                        top: 2,
                        bottom: 2,
                    })
                    .desired_width(f32::INFINITY),
            )
            .labelled_by(field_label.id);
        changed |= response.changed();
        let browse_rect = egui::Rect::from_min_size(
            response.rect.right_top() + egui::vec2(-28.0, 2.0),
            egui::vec2(24.0, 20.0),
        );
        let browse = ui
            .interact(
                browse_rect,
                field_label.id.with("browse"),
                egui::Sense::click(),
            )
            .localized_hover(select_label(label));
        if browse.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            ui.painter()
                .rect_filled(browse_rect, CornerRadius::same(3), palette(ui).hover);
        }
        ui.painter().text(
            browse_rect.center(),
            egui::Align2::CENTER_CENTER,
            "…",
            FontId::new(12.0, FontFamily::Proportional),
            palette(ui).muted,
        );
        browse.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, select_label(label))
        });
        if browse.clicked()
            && let Some(selected) = picker(&select_label(label), path.as_deref())
        {
            text = selected.display().to_string();
            changed = true;
        }
        action.map(|(label, enabled)| {
            ui.add_enabled(
                enabled,
                localized_button(label).min_size(egui::vec2(104.0, 24.0)),
            )
        })
    });
    if changed {
        *path = (!text.trim().is_empty()).then(|| PathBuf::from(text.trim()));
    }
    (changed, action_response.inner)
}

pub(super) fn text_field(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut String,
    hint: &str,
) -> egui::Response {
    ui.horizontal(|ui| {
        let label = field_label(ui, label, FIELD_LABEL_WIDTH);
        ui.add_sized(
            [ui.available_width(), 24.0],
            egui::TextEdit::singleline(value)
                .hint_text(localized(hint))
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id)
    })
    .inner
}

pub(super) fn readonly_field(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        field_label(ui, label, FIELD_LABEL_WIDTH);
        ui.localized_label(RichText::new(value).color(palette(ui).muted));
    });
}

/// Compact fixed 560 x 420 window options shared by normal and trial startup.
pub fn app_native_options(position: WindowPosition) -> eframe::NativeOptions {
    let viewport = eframe::egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
        .with_inner_size([560.0, 420.0])
        .with_min_inner_size([560.0, 420.0])
        .with_resizable(false)
        .with_maximize_button(false)
        .with_icon(app_icon());
    let viewport = viewport.with_position([position.x as f32, position.y as f32]);
    eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    }
}

fn app_icon() -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../assets/app-icon.png"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
