//! Minimal offline stand-in for `slint` 1.19.
//!
//! The real crate needs network downloads and a GUI backend, so the Linux
//! verification harness type-checks `rm-ui/src/main.rs` and `app.rs` against
//! this stub. It mirrors the API surface generated from `ui/*.slint`:
//! properties, callbacks, `Weak`/`upgrade`, models and timers.
#![allow(clippy::all)]

use std::cell::RefCell;
use std::rc::{Rc, Weak as RcWeak};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Strings and models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SharedString(pub String);

impl From<&str> for SharedString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}
impl From<String> for SharedString {
    fn from(value: String) -> Self {
        Self(value)
    }
}
impl std::fmt::Display for SharedString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl SharedString {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub struct VecModel<T> {
    items: Vec<T>,
}

impl<T> VecModel<T> {
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl<T> From<Vec<T>> for VecModel<T> {
    fn from(items: Vec<T>) -> Self {
        Self { items }
    }
}

/// Mirror of `slint::Model` (real Slint: `trait Model { type Data; ... }`).
///
/// Note the real trait has NO inherent `iter`/`row_count` on `ModelRc`; those
/// come from this trait (`Model::iter(&self)`, `Model::row_count(&self)`), and
/// `ModelRc<T>` implements `Model<Data = T>`. Keeping the same shape here means
/// the Linux harness rejects the same code real Slint rejects.
pub trait Model {
    type Data;
    fn row_count(&self) -> usize;
    fn row_data(&self, row: usize) -> Option<Self::Data>;
    fn iter(&self) -> ModelIterator<'_, Self>
    where
        Self: Sized,
    {
        ModelIterator {
            model: self,
            row: 0,
        }
    }
}

pub struct ModelIterator<'a, M: Model + ?Sized> {
    model: &'a M,
    row: usize,
}

impl<'a, M: Model + ?Sized> Iterator for ModelIterator<'a, M> {
    type Item = M::Data;
    fn next(&mut self) -> Option<Self::Item> {
        if self.row >= self.model.row_count() {
            return None;
        }
        let row = self.row;
        self.row += 1;
        self.model.row_data(row)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.model.row_count();
        (len, Some(len))
    }
}

impl<M: Model + ?Sized> ExactSizeIterator for ModelIterator<'_, M> {}

impl<T: Clone> Model for VecModel<T> {
    type Data = T;
    fn row_count(&self) -> usize {
        self.items.len()
    }
    fn row_data(&self, row: usize) -> Option<T> {
        self.items.get(row).cloned()
    }
}

impl<T> Model for ModelRc<T> {
    type Data = T;
    fn row_count(&self) -> usize {
        self.0.as_ref().map_or(0, |model| model.row_count())
    }
    fn row_data(&self, row: usize) -> Option<T> {
        self.0.as_ref().and_then(|model| model.row_data(row))
    }
}

pub struct ModelRc<T>(Option<Rc<dyn Model<Data = T>>>);

impl<T> ModelRc<T> {
    /// Mirrors `slint::ModelRc::new(model)`.
    pub fn new(model: impl Model<Data = T> + 'static) -> Self {
        Self(Some(Rc::new(model)))
    }
}

impl<T> Clone for ModelRc<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> Default for ModelRc<T> {
    fn default() -> Self {
        Self(None)
    }
}
impl<T> std::fmt::Debug for ModelRc<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModelRc(dyn Model)")
    }
}

/// Mirror of `slint::ModelExt` (used by `slint::include_modules!()`'s
/// `pub use slint::{..., ModelExt as _}` prelude import).
pub trait ModelExt: Model {
    fn row_data_tracked(&self, row: usize) -> Option<Self::Data> {
        self.row_data(row)
    }
}
impl<M: Model + ?Sized> ModelExt for M {}

// ---------------------------------------------------------------------------
// Color (mirror of slint::Color, argb-encoded 0xAARRGGBB)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Color(pub u32);

impl Color {
    /// Constructs a colour from `0xAARRGGBB`.
    #[must_use]
    pub const fn from_argb_encoded(encoded: u32) -> Self {
        Self(encoded)
    }
    /// Returns `0xAARRGGBB`.
    #[must_use]
    pub const fn as_argb_encoded(&self) -> u32 {
        self.0
    }
    /// Constructs a colour from alpha/red/green/blue bytes.
    #[must_use]
    pub const fn from_argb_u8(alpha: u8, red: u8, green: u8, blue: u8) -> Self {
        Self(((alpha as u32) << 24) | ((red as u32) << 16) | ((green as u32) << 8) | (blue as u32))
    }
    /// Constructs an opaque colour from red/green/blue bytes.
    #[must_use]
    pub const fn from_rgb_u8(red: u8, green: u8, blue: u8) -> Self {
        Self::from_argb_u8(255, red, green, blue)
    }
}

// ---------------------------------------------------------------------------
// Platform error
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct PlatformError;

impl std::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Slint platform error (stub)")
    }
}
impl std::error::Error for PlatformError {}

// ---------------------------------------------------------------------------
// Timers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerMode {
    SingleShot,
    Repeated,
}

#[derive(Default)]
pub struct Timer {
    callback: Rc<RefCell<Option<Box<dyn FnMut()>>>>,
}
impl Timer {
    pub fn default_stub() -> Self {
        Self::default()
    }
    pub fn start(&self, _mode: TimerMode, _interval: Duration, callback: impl FnMut() + 'static) {
        *self.callback.borrow_mut() = Some(Box::new(callback));
    }
    pub fn stop(&self) {
        *self.callback.borrow_mut() = None;
    }
    /// Test-only helper: runs the registered callback once.
    pub fn fire(&self) {
        if let Some(callback) = self.callback.borrow_mut().as_mut() {
            callback();
        }
    }
}

// ---------------------------------------------------------------------------
// Generated UI bindings (mirror of `ui/main.slint` + `ui/tray.slint`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChannelModel {
    pub name: SharedString,
    pub volume: f32,
    pub peak_l: f32,
    pub peak_r: f32,
    pub muted: bool,
    pub clipped: bool,
    pub pending: bool,
    pub loop_warning: bool,
    pub has_error: bool,
    pub bus: SharedString,
    pub exclusive: bool,
    pub plugin_id: SharedString,
    pub plugin_bypassed: bool,
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StageModel {
    pub key: SharedString,
    pub label: SharedString,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SliderModel {
    pub key: SharedString,
    pub label: SharedString,
    pub value: f32,
    pub value_text: SharedString,
    pub min_value: f32,
    pub max_value: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct EqBandModel {
    pub label: SharedString,
    pub freq: f32,
    pub freq_text: SharedString,
    pub gain: f32,
    pub gain_text: SharedString,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DspModel {
    pub dirty: bool,
    pub error_text: SharedString,
    pub stages: ModelRc<StageModel>,
    pub sliders: ModelRc<SliderModel>,
    pub eq_bands: ModelRc<EqBandModel>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClipModel {
    pub id: SharedString,
    pub label: SharedString,
    pub bus: SharedString,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingRowModel {
    pub key: SharedString,
    pub label: SharedString,
    pub value_text: SharedString,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProfileEntryModel {
    pub name: SharedString,
    pub active: bool,
}

/// Mirror of `HiddenChannelModel` (hidden channels listed in Settings).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HiddenChannelModel {
    pub index: i32,
    pub name: SharedString,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingsLabels {
    pub title: SharedString,
    pub theme: SharedString,
    pub theme_path: SharedString,
    pub language: SharedString,
    pub view_mode: SharedString,
    pub backup: SharedString,
    pub backup_auto: SharedString,
    pub backup_days: SharedString,
    pub backup_files: SharedString,
    pub diagnostics: SharedString,
    pub diagnostic_wav: SharedString,
    pub hotkeys: SharedString,
    pub profiles: SharedString,
    pub profile_name: SharedString,
    pub save: SharedString,
    pub reset: SharedString,
    pub close: SharedString,
    pub hidden_channels: SharedString,
    pub show: SharedString,
    pub monitor_device: SharedString,
    pub stream_device: SharedString,
    pub profile_export: SharedString,
    pub profile_delete: SharedString,
}

#[derive(Default)]
struct MainWindowProps {
    channels: Option<ModelRc<ChannelModel>>,
    monitor_device: SharedString,
    stream_device: SharedString,
    stream_bus_enabled: bool,
    status_text: SharedString,
    monitor_bus_title: SharedString,
    stream_bus_title: SharedString,
    stream_unavailable_text: SharedString,
    channel_mute_text: SharedString,
    channel_muted_text: SharedString,
    channel_pending_text: SharedString,
    channel_loop_text: SharedString,
    theme_bg: Color,
    theme_surface: Color,
    theme_surface_raised: Color,
    theme_border: Color,
    theme_text: Color,
    theme_text_muted: Color,
    theme_accent: Color,
    theme_meter_track: Color,
    theme_meter_ok: Color,
    theme_meter_warn: Color,
    theme_meter_hot: Color,
    theme_clip: Color,
    theme_error: Color,
    view_width: i32,
    view_height: i32,
    show_channels: bool,
    show_toolbars: bool,
    master_monitor_volume: f32,
    master_monitor_muted: bool,
    master_stream_volume: f32,
    master_stream_muted: bool,
    master_monitor_volume_text: SharedString,
    master_stream_volume_text: SharedString,
    master_monitor_peak_l: f32,
    master_monitor_peak_r: f32,
    master_monitor_peak_text: SharedString,
    master_stream_peak_l: f32,
    master_stream_peak_r: f32,
    master_stream_peak_text: SharedString,
    hidden: bool,
    dsp_active: bool,
    dsp_channel_name: SharedString,
    dsp: Option<DspModel>,
    soundboard_enabled: bool,
    soundboard_clips: Option<ModelRc<ClipModel>>,
    soundboard_status: SharedString,
    exclusive_active: bool,
    exclusive_owner: SharedString,
    chat_enabled: bool,
    chat_status: SharedString,
    chat_transcript: SharedString,
    chat_channel: SharedString,
    plugin_enabled: bool,
    plugin_status: SharedString,
    settings_open: bool,
    settings_theme: SharedString,
    settings_theme_path: SharedString,
    settings_language: SharedString,
    settings_view_mode: SharedString,
    settings_backup_auto: bool,
    settings_backup_days_text: SharedString,
    settings_backup_files_text: SharedString,
    settings_diagnostic_wav: bool,
    settings_status: SharedString,
    settings_profile_name: SharedString,
    settings_labels: SettingsLabels,
    settings_hotkeys: Option<ModelRc<SettingRowModel>>,
    settings_profiles: Option<ModelRc<ProfileEntryModel>>,
    settings_hidden_channels: Option<ModelRc<HiddenChannelModel>>,
    settings_monitor_device: SharedString,
    settings_stream_device: SharedString,
    settings_export_path: SharedString,
    notice_visible: bool,
    notice_text: SharedString,
}

#[allow(clippy::type_complexity)]
#[derive(Default)]
struct MainWindowCallbacks {
    channel_volume_changed: Option<Box<dyn FnMut(i32, f32)>>,
    channel_mute_toggled: Option<Box<dyn FnMut(i32)>>,
    master_volume_changed: Option<Box<dyn FnMut(SharedString, f32)>>,
    channel_bus_toggled: Option<Box<dyn FnMut(i32)>>,
    channel_moved: Option<Box<dyn FnMut(i32, i32)>>,
    master_mute_toggled: Option<Box<dyn FnMut(SharedString)>>,
    quit_requested: Option<Box<dyn FnMut()>>,
    channel_dsp_requested: Option<Box<dyn FnMut(i32)>>,
    dsp_stage_toggled: Option<Box<dyn FnMut(SharedString, bool)>>,
    dsp_param_changed: Option<Box<dyn FnMut(SharedString, f32)>>,
    dsp_eq_band_changed: Option<Box<dyn FnMut(i32, SharedString, f32)>>,
    dsp_reset_requested: Option<Box<dyn FnMut()>>,
    dsp_commit_requested: Option<Box<dyn FnMut()>>,
    dsp_closed: Option<Box<dyn FnMut()>>,
    soundboard_triggered: Option<Box<dyn FnMut(SharedString)>>,
    soundboard_stop_requested: Option<Box<dyn FnMut()>>,
    channel_exclusive_toggled: Option<Box<dyn FnMut(i32)>>,
    exclusive_leave_requested: Option<Box<dyn FnMut()>>,
    chat_connect_requested: Option<Box<dyn FnMut(SharedString)>>,
    chat_disconnect_requested: Option<Box<dyn FnMut()>>,
    channel_plugin_requested: Option<Box<dyn FnMut(i32)>>,
    channel_plugin_bypass_toggled: Option<Box<dyn FnMut(i32)>>,
    settings_open_requested: Option<Box<dyn FnMut()>>,
    settings_closed: Option<Box<dyn FnMut()>>,
    settings_theme_chosen: Option<Box<dyn FnMut(SharedString)>>,
    settings_theme_path_changed: Option<Box<dyn FnMut(SharedString)>>,
    settings_language_chosen: Option<Box<dyn FnMut(SharedString)>>,
    settings_view_mode_chosen: Option<Box<dyn FnMut(SharedString)>>,
    settings_backup_auto_toggled: Option<Box<dyn FnMut()>>,
    settings_backup_days_changed: Option<Box<dyn FnMut(i32)>>,
    settings_backup_files_changed: Option<Box<dyn FnMut(i32)>>,
    settings_diagnostic_wav_toggled: Option<Box<dyn FnMut()>>,
    settings_hotkey_changed: Option<Box<dyn FnMut(SharedString, SharedString)>>,
    settings_profile_chosen: Option<Box<dyn FnMut(SharedString)>>,
    settings_profile_name_edited: Option<Box<dyn FnMut(SharedString)>>,
    settings_profile_save_requested: Option<Box<dyn FnMut()>>,
    settings_channel_shown: Option<Box<dyn FnMut(i32)>>,
    settings_monitor_device_changed: Option<Box<dyn FnMut(SharedString)>>,
    settings_stream_device_changed: Option<Box<dyn FnMut(SharedString)>>,
    settings_profile_delete_requested: Option<Box<dyn FnMut(i32)>>,
    settings_export_path_changed: Option<Box<dyn FnMut(SharedString)>>,
    settings_profile_export_requested: Option<Box<dyn FnMut()>>,
    settings_beta_test_requested: Option<Box<dyn FnMut()>>,
    settings_update_requested: Option<Box<dyn FnMut()>>,
    notice_dismissed: Option<Box<dyn FnMut()>>,
    channel_visibility_toggled: Option<Box<dyn FnMut(i32)>>,
}

struct WindowData {
    props: RefCell<MainWindowProps>,
    callbacks: RefCell<MainWindowCallbacks>,
}

pub struct MainWindow {
    data: Rc<WindowData>,
}

impl Clone for MainWindow {
    fn clone(&self) -> Self {
        Self {
            data: Rc::clone(&self.data),
        }
    }
}

/// Mirror of `slint::Weak<MainWindow>`.
pub struct Weak {
    data: RcWeak<WindowData>,
}

impl Clone for Weak {
    fn clone(&self) -> Self {
        Self {
            data: self.data.clone(),
        }
    }
}

impl Weak {
    #[must_use]
    pub fn upgrade(&self) -> Option<MainWindow> {
        self.data.upgrade().map(|data| MainWindow { data })
    }
}

/// Mirror of `slint::ComponentHandle` (the real trait that carries `run`,
/// `show`, `hide`, `as_weak` and `clone_strong` for generated components).
pub trait ComponentHandle: Sized {
    /// Mirrors `ComponentHandle::as_weak`.
    fn as_weak(&self) -> Weak;
    /// Mirrors `ComponentHandle::clone_strong`.
    #[must_use]
    fn clone_strong(&self) -> Self;
    /// Mirrors `ComponentHandle::show`.
    fn show(&self) -> Result<(), PlatformError>;
    /// Mirrors `ComponentHandle::hide`.
    fn hide(&self) -> Result<(), PlatformError>;
    /// Mirrors `ComponentHandle::run` (added so `use slint::ComponentHandle;`
    /// in `main.rs` is exercised instead of reported as unused).
    fn run(&self) -> Result<(), PlatformError>;
}

impl MainWindow {
    /// Creates the window instance.
    ///
    /// # Errors
    ///
    /// Never fails in the stub; the signature matches Slint.
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            data: Rc::new(WindowData {
                props: RefCell::new(MainWindowProps {
                    channels: None,
                    master_monitor_volume: 1.0,
                    master_stream_volume: 1.0,
                    ..MainWindowProps::default()
                }),
                callbacks: RefCell::new(MainWindowCallbacks::default()),
            }),
        })
    }

    #[must_use]
    pub fn as_weak(&self) -> Weak {
        Weak {
            data: Rc::downgrade(&self.data),
        }
    }
    pub fn run(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    pub fn show(&self) -> Result<(), PlatformError> {
        self.data.props.borrow_mut().hidden = false;
        Ok(())
    }
    pub fn hide(&self) -> Result<(), PlatformError> {
        self.data.props.borrow_mut().hidden = true;
        Ok(())
    }

    // -- setters ---------------------------------------------------------
    pub fn set_channels(&self, value: ModelRc<ChannelModel>) {
        self.data.props.borrow_mut().channels = Some(value);
    }
    pub fn set_monitor_device(&self, value: SharedString) {
        self.data.props.borrow_mut().monitor_device = value;
    }
    /// Mirrors the generated getter of the `monitor-device` property.
    #[must_use]
    pub fn get_monitor_device(&self) -> SharedString {
        self.data.props.borrow().monitor_device.clone()
    }
    pub fn set_stream_device(&self, value: SharedString) {
        self.data.props.borrow_mut().stream_device = value;
    }
    /// Mirrors the generated getter of the `stream-device` property.
    #[must_use]
    pub fn get_stream_device(&self) -> SharedString {
        self.data.props.borrow().stream_device.clone()
    }
    pub fn set_stream_bus_enabled(&self, value: bool) {
        self.data.props.borrow_mut().stream_bus_enabled = value;
    }
    pub fn set_monitor_bus_title(&self, value: SharedString) {
        self.data.props.borrow_mut().monitor_bus_title = value;
    }
    pub fn set_stream_bus_title(&self, value: SharedString) {
        self.data.props.borrow_mut().stream_bus_title = value;
    }
    pub fn set_stream_unavailable_text(&self, value: SharedString) {
        self.data.props.borrow_mut().stream_unavailable_text = value;
    }
    pub fn set_channel_mute_text(&self, value: SharedString) {
        self.data.props.borrow_mut().channel_mute_text = value;
    }
    pub fn set_channel_muted_text(&self, value: SharedString) {
        self.data.props.borrow_mut().channel_muted_text = value;
    }
    pub fn set_channel_pending_text(&self, value: SharedString) {
        self.data.props.borrow_mut().channel_pending_text = value;
    }
    pub fn set_channel_loop_text(&self, value: SharedString) {
        self.data.props.borrow_mut().channel_loop_text = value;
    }
    pub fn set_theme_bg(&self, value: Color) {
        self.data.props.borrow_mut().theme_bg = value;
    }
    pub fn set_theme_surface(&self, value: Color) {
        self.data.props.borrow_mut().theme_surface = value;
    }
    pub fn set_theme_surface_raised(&self, value: Color) {
        self.data.props.borrow_mut().theme_surface_raised = value;
    }
    pub fn set_theme_border(&self, value: Color) {
        self.data.props.borrow_mut().theme_border = value;
    }
    pub fn set_theme_text(&self, value: Color) {
        self.data.props.borrow_mut().theme_text = value;
    }
    pub fn set_theme_text_muted(&self, value: Color) {
        self.data.props.borrow_mut().theme_text_muted = value;
    }
    pub fn set_theme_accent(&self, value: Color) {
        self.data.props.borrow_mut().theme_accent = value;
    }
    pub fn set_theme_meter_track(&self, value: Color) {
        self.data.props.borrow_mut().theme_meter_track = value;
    }
    pub fn set_theme_meter_ok(&self, value: Color) {
        self.data.props.borrow_mut().theme_meter_ok = value;
    }
    pub fn set_theme_meter_warn(&self, value: Color) {
        self.data.props.borrow_mut().theme_meter_warn = value;
    }
    pub fn set_theme_meter_hot(&self, value: Color) {
        self.data.props.borrow_mut().theme_meter_hot = value;
    }
    pub fn set_theme_clip(&self, value: Color) {
        self.data.props.borrow_mut().theme_clip = value;
    }
    pub fn set_theme_error(&self, value: Color) {
        self.data.props.borrow_mut().theme_error = value;
    }
    pub fn set_view_width(&self, value: i32) {
        self.data.props.borrow_mut().view_width = value;
    }
    pub fn set_view_height(&self, value: i32) {
        self.data.props.borrow_mut().view_height = value;
    }
    pub fn set_show_channels(&self, value: bool) {
        self.data.props.borrow_mut().show_channels = value;
    }
    pub fn set_show_toolbars(&self, value: bool) {
        self.data.props.borrow_mut().show_toolbars = value;
    }
    #[must_use]
    pub fn get_theme_bg(&self) -> Color {
        self.data.props.borrow().theme_bg
    }
    #[must_use]
    pub fn get_theme_accent(&self) -> Color {
        self.data.props.borrow().theme_accent
    }
    #[must_use]
    pub fn get_view_width(&self) -> i32 {
        self.data.props.borrow().view_width
    }
    #[must_use]
    pub fn get_view_height(&self) -> i32 {
        self.data.props.borrow().view_height
    }
    #[must_use]
    pub fn get_show_channels(&self) -> bool {
        self.data.props.borrow().show_channels
    }
    #[must_use]
    pub fn get_show_toolbars(&self) -> bool {
        self.data.props.borrow().show_toolbars
    }
    #[must_use]
    pub fn get_monitor_bus_title(&self) -> SharedString {
        self.data.props.borrow().monitor_bus_title.clone()
    }
    #[must_use]
    pub fn get_stream_bus_title(&self) -> SharedString {
        self.data.props.borrow().stream_bus_title.clone()
    }
    #[must_use]
    pub fn get_stream_unavailable_text(&self) -> SharedString {
        self.data.props.borrow().stream_unavailable_text.clone()
    }
    #[must_use]
    pub fn get_channel_mute_text(&self) -> SharedString {
        self.data.props.borrow().channel_mute_text.clone()
    }
    #[must_use]
    pub fn get_channel_muted_text(&self) -> SharedString {
        self.data.props.borrow().channel_muted_text.clone()
    }
    #[must_use]
    pub fn get_channel_pending_text(&self) -> SharedString {
        self.data.props.borrow().channel_pending_text.clone()
    }
    #[must_use]
    pub fn get_channel_loop_text(&self) -> SharedString {
        self.data.props.borrow().channel_loop_text.clone()
    }
    pub fn set_status_text(&self, value: SharedString) {
        self.data.props.borrow_mut().status_text = value;
    }
    pub fn set_master_monitor_volume(&self, value: f32) {
        self.data.props.borrow_mut().master_monitor_volume = value;
    }
    pub fn set_master_monitor_muted(&self, value: bool) {
        self.data.props.borrow_mut().master_monitor_muted = value;
    }
    pub fn set_master_stream_volume(&self, value: f32) {
        self.data.props.borrow_mut().master_stream_volume = value;
    }
    pub fn set_master_stream_muted(&self, value: bool) {
        self.data.props.borrow_mut().master_stream_muted = value;
    }
    pub fn set_master_monitor_volume_text(&self, value: SharedString) {
        self.data.props.borrow_mut().master_monitor_volume_text = value;
    }
    pub fn set_master_stream_volume_text(&self, value: SharedString) {
        self.data.props.borrow_mut().master_stream_volume_text = value;
    }
    pub fn set_master_monitor_peak_l(&self, value: f32) {
        self.data.props.borrow_mut().master_monitor_peak_l = value;
    }
    pub fn set_master_monitor_peak_r(&self, value: f32) {
        self.data.props.borrow_mut().master_monitor_peak_r = value;
    }
    pub fn set_master_stream_peak_l(&self, value: f32) {
        self.data.props.borrow_mut().master_stream_peak_l = value;
    }
    pub fn set_master_stream_peak_r(&self, value: f32) {
        self.data.props.borrow_mut().master_stream_peak_r = value;
    }
    pub fn set_master_monitor_peak_text(&self, value: SharedString) {
        self.data.props.borrow_mut().master_monitor_peak_text = value;
    }
    pub fn set_master_stream_peak_text(&self, value: SharedString) {
        self.data.props.borrow_mut().master_stream_peak_text = value;
    }
    #[must_use]
    pub fn get_master_monitor_peak_l(&self) -> f32 {
        self.data.props.borrow().master_monitor_peak_l
    }
    #[must_use]
    pub fn get_master_monitor_peak_r(&self) -> f32 {
        self.data.props.borrow().master_monitor_peak_r
    }
    #[must_use]
    pub fn get_master_stream_peak_l(&self) -> f32 {
        self.data.props.borrow().master_stream_peak_l
    }
    #[must_use]
    pub fn get_master_stream_peak_r(&self) -> f32 {
        self.data.props.borrow().master_stream_peak_r
    }
    #[must_use]
    pub fn get_master_monitor_peak_text(&self) -> SharedString {
        self.data.props.borrow().master_monitor_peak_text.clone()
    }
    #[must_use]
    pub fn get_master_stream_peak_text(&self) -> SharedString {
        self.data.props.borrow().master_stream_peak_text.clone()
    }
    pub fn set_dsp_active(&self, value: bool) {
        self.data.props.borrow_mut().dsp_active = value;
    }
    pub fn set_dsp_channel_name(&self, value: SharedString) {
        self.data.props.borrow_mut().dsp_channel_name = value;
    }
    pub fn set_dsp(&self, value: DspModel) {
        self.data.props.borrow_mut().dsp = Some(value);
    }
    pub fn set_soundboard_enabled(&self, value: bool) {
        self.data.props.borrow_mut().soundboard_enabled = value;
    }
    pub fn set_soundboard_clips(&self, value: ModelRc<ClipModel>) {
        self.data.props.borrow_mut().soundboard_clips = Some(value);
    }
    pub fn set_soundboard_status(&self, value: SharedString) {
        self.data.props.borrow_mut().soundboard_status = value;
    }
    pub fn set_exclusive_active(&self, value: bool) {
        self.data.props.borrow_mut().exclusive_active = value;
    }
    pub fn set_exclusive_owner(&self, value: SharedString) {
        self.data.props.borrow_mut().exclusive_owner = value;
    }
    pub fn get_exclusive_active(&self) -> bool {
        self.data.props.borrow().exclusive_active
    }
    pub fn get_exclusive_owner(&self) -> SharedString {
        self.data.props.borrow().exclusive_owner.clone()
    }
    pub fn set_chat_enabled(&self, value: bool) {
        self.data.props.borrow_mut().chat_enabled = value;
    }
    pub fn set_chat_status(&self, value: SharedString) {
        self.data.props.borrow_mut().chat_status = value;
    }
    pub fn set_chat_transcript(&self, value: SharedString) {
        self.data.props.borrow_mut().chat_transcript = value;
    }
    pub fn set_chat_channel(&self, value: SharedString) {
        self.data.props.borrow_mut().chat_channel = value;
    }
    pub fn set_plugin_enabled(&self, value: bool) {
        self.data.props.borrow_mut().plugin_enabled = value;
    }
    pub fn set_plugin_status(&self, value: SharedString) {
        self.data.props.borrow_mut().plugin_status = value;
    }
    #[must_use]
    pub fn get_plugin_enabled(&self) -> bool {
        self.data.props.borrow().plugin_enabled
    }
    #[must_use]
    pub fn get_plugin_status(&self) -> SharedString {
        self.data.props.borrow().plugin_status.clone()
    }
    #[must_use]
    pub fn get_chat_enabled(&self) -> bool {
        self.data.props.borrow().chat_enabled
    }
    #[must_use]
    pub fn get_chat_status(&self) -> SharedString {
        self.data.props.borrow().chat_status.clone()
    }
    #[must_use]
    pub fn get_chat_transcript(&self) -> SharedString {
        self.data.props.borrow().chat_transcript.clone()
    }
    #[must_use]
    pub fn get_chat_channel(&self) -> SharedString {
        self.data.props.borrow().chat_channel.clone()
    }
    #[must_use]
    pub fn get_soundboard_enabled(&self) -> bool {
        self.data.props.borrow().soundboard_enabled
    }
    #[must_use]
    pub fn get_soundboard_clips(&self) -> ModelRc<ClipModel> {
        self.data
            .props
            .borrow()
            .soundboard_clips
            .clone()
            .unwrap_or_default()
    }
    #[must_use]
    pub fn get_soundboard_status(&self) -> SharedString {
        self.data.props.borrow().soundboard_status.clone()
    }
    #[must_use]
    pub fn get_dsp_active(&self) -> bool {
        self.data.props.borrow().dsp_active
    }
    #[must_use]
    pub fn get_dsp_channel_name(&self) -> SharedString {
        self.data.props.borrow().dsp_channel_name.clone()
    }
    #[must_use]
    pub fn get_dsp(&self) -> DspModel {
        self.data.props.borrow().dsp.clone().unwrap_or_default()
    }

    // -- getters (tests) -------------------------------------------------
    #[must_use]
    pub fn get_channels(&self) -> ModelRc<ChannelModel> {
        self.data
            .props
            .borrow()
            .channels
            .clone()
            .unwrap_or_default()
    }
    #[must_use]
    pub fn get_status_text(&self) -> SharedString {
        self.data.props.borrow().status_text.clone()
    }
    #[must_use]
    pub fn get_master_monitor_volume(&self) -> f32 {
        self.data.props.borrow().master_monitor_volume
    }
    #[must_use]
    pub fn get_master_monitor_muted(&self) -> bool {
        self.data.props.borrow().master_monitor_muted
    }
    #[must_use]
    pub fn get_master_stream_muted(&self) -> bool {
        self.data.props.borrow().master_stream_muted
    }
    #[must_use]
    pub fn get_master_monitor_volume_text(&self) -> SharedString {
        self.data.props.borrow().master_monitor_volume_text.clone()
    }
    #[must_use]
    pub fn get_stream_bus_enabled(&self) -> bool {
        self.data.props.borrow().stream_bus_enabled
    }
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        self.data.props.borrow().hidden
    }

    // -- settings payload + callbacks stub --------------------------------
    pub fn set_settings_open(&self, value: bool) {
        self.data.props.borrow_mut().settings_open = value;
    }
    pub fn set_settings_theme(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_theme = value;
    }
    pub fn set_settings_theme_path(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_theme_path = value;
    }
    pub fn set_settings_language(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_language = value;
    }
    pub fn set_settings_view_mode(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_view_mode = value;
    }
    pub fn set_settings_backup_auto(&self, value: bool) {
        self.data.props.borrow_mut().settings_backup_auto = value;
    }
    pub fn set_settings_backup_days_text(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_backup_days_text = value;
    }
    pub fn set_settings_backup_files_text(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_backup_files_text = value;
    }
    pub fn set_settings_diagnostic_wav(&self, value: bool) {
        self.data.props.borrow_mut().settings_diagnostic_wav = value;
    }
    pub fn set_settings_status(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_status = value;
    }
    pub fn set_settings_profile_name(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_profile_name = value;
    }
    pub fn set_settings_labels(&self, value: SettingsLabels) {
        self.data.props.borrow_mut().settings_labels = value;
    }
    pub fn set_settings_hotkeys(&self, value: ModelRc<SettingRowModel>) {
        self.data.props.borrow_mut().settings_hotkeys = Some(value);
    }
    pub fn set_settings_profiles(&self, value: ModelRc<ProfileEntryModel>) {
        self.data.props.borrow_mut().settings_profiles = Some(value);
    }

    #[must_use]
    pub fn get_settings_open(&self) -> bool {
        self.data.props.borrow().settings_open
    }
    #[must_use]
    pub fn get_settings_theme(&self) -> SharedString {
        self.data.props.borrow().settings_theme.clone()
    }
    #[must_use]
    pub fn get_settings_theme_path(&self) -> SharedString {
        self.data.props.borrow().settings_theme_path.clone()
    }
    #[must_use]
    pub fn get_settings_language(&self) -> SharedString {
        self.data.props.borrow().settings_language.clone()
    }
    #[must_use]
    pub fn get_settings_view_mode(&self) -> SharedString {
        self.data.props.borrow().settings_view_mode.clone()
    }
    #[must_use]
    pub fn get_settings_backup_auto(&self) -> bool {
        self.data.props.borrow().settings_backup_auto
    }
    #[must_use]
    pub fn get_settings_backup_days_text(&self) -> SharedString {
        self.data.props.borrow().settings_backup_days_text.clone()
    }
    #[must_use]
    pub fn get_settings_backup_files_text(&self) -> SharedString {
        self.data.props.borrow().settings_backup_files_text.clone()
    }
    #[must_use]
    pub fn get_settings_diagnostic_wav(&self) -> bool {
        self.data.props.borrow().settings_diagnostic_wav
    }
    #[must_use]
    pub fn get_settings_status(&self) -> SharedString {
        self.data.props.borrow().settings_status.clone()
    }
    #[must_use]
    pub fn get_settings_profile_name(&self) -> SharedString {
        self.data.props.borrow().settings_profile_name.clone()
    }
    #[must_use]
    pub fn get_settings_labels(&self) -> SettingsLabels {
        self.data.props.borrow().settings_labels.clone()
    }
    #[must_use]
    pub fn get_settings_hotkeys(&self) -> ModelRc<SettingRowModel> {
        self.data
            .props
            .borrow()
            .settings_hotkeys
            .clone()
            .unwrap_or_default()
    }
    #[must_use]
    pub fn get_settings_profiles(&self) -> ModelRc<ProfileEntryModel> {
        self.data
            .props
            .borrow()
            .settings_profiles
            .clone()
            .unwrap_or_default()
    }


    // -- notice banner, hidden channels, devices, profiles (§0.6/§3.3) --
    pub fn set_settings_hidden_channels(&self, value: ModelRc<HiddenChannelModel>) {
        self.data.props.borrow_mut().settings_hidden_channels = Some(value);
    }
    pub fn get_settings_hidden_channels(&self) -> ModelRc<HiddenChannelModel> {
        self.data
            .props
            .borrow()
            .settings_hidden_channels
            .clone()
            .unwrap_or_default()
    }
    pub fn set_settings_monitor_device(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_monitor_device = value;
    }
    pub fn get_settings_monitor_device(&self) -> SharedString {
        self.data.props.borrow().settings_monitor_device.clone()
    }
    pub fn set_settings_stream_device(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_stream_device = value;
    }
    pub fn get_settings_stream_device(&self) -> SharedString {
        self.data.props.borrow().settings_stream_device.clone()
    }
    pub fn set_settings_export_path(&self, value: SharedString) {
        self.data.props.borrow_mut().settings_export_path = value;
    }
    pub fn get_settings_export_path(&self) -> SharedString {
        self.data.props.borrow().settings_export_path.clone()
    }
    pub fn set_notice_visible(&self, value: bool) {
        self.data.props.borrow_mut().notice_visible = value;
    }
    pub fn get_notice_visible(&self) -> bool {
        self.data.props.borrow().notice_visible
    }
    pub fn set_notice_text(&self, value: SharedString) {
        self.data.props.borrow_mut().notice_text = value;
    }
    pub fn get_notice_text(&self) -> SharedString {
        self.data.props.borrow().notice_text.clone()
    }

    // -- callbacks -------------------------------------------------------
    pub fn on_channel_volume_changed(&self, callback: impl FnMut(i32, f32) + 'static) {
        self.data.callbacks.borrow_mut().channel_volume_changed = Some(Box::new(callback));
    }
    pub fn on_channel_mute_toggled(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_mute_toggled = Some(Box::new(callback));
    }
    pub fn on_master_volume_changed(&self, callback: impl FnMut(SharedString, f32) + 'static) {
        self.data.callbacks.borrow_mut().master_volume_changed = Some(Box::new(callback));
    }
    pub fn on_channel_bus_toggled(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_bus_toggled = Some(Box::new(callback));
    }
    pub fn on_channel_moved(&self, callback: impl FnMut(i32, i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_moved = Some(Box::new(callback));
    }
    pub fn on_master_mute_toggled(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().master_mute_toggled = Some(Box::new(callback));
    }
    pub fn on_quit_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().quit_requested = Some(Box::new(callback));
    }
    pub fn on_channel_dsp_requested(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_dsp_requested = Some(Box::new(callback));
    }
    pub fn on_dsp_stage_toggled(&self, callback: impl FnMut(SharedString, bool) + 'static) {
        self.data.callbacks.borrow_mut().dsp_stage_toggled = Some(Box::new(callback));
    }
    pub fn on_dsp_param_changed(&self, callback: impl FnMut(SharedString, f32) + 'static) {
        self.data.callbacks.borrow_mut().dsp_param_changed = Some(Box::new(callback));
    }
    pub fn on_dsp_eq_band_changed(
        &self,
        callback: impl FnMut(i32, SharedString, f32) + 'static,
    ) {
        self.data.callbacks.borrow_mut().dsp_eq_band_changed = Some(Box::new(callback));
    }
    pub fn on_dsp_reset_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().dsp_reset_requested = Some(Box::new(callback));
    }
    pub fn on_dsp_commit_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().dsp_commit_requested = Some(Box::new(callback));
    }
    pub fn on_dsp_closed(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().dsp_closed = Some(Box::new(callback));
    }
    pub fn on_soundboard_triggered(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().soundboard_triggered = Some(Box::new(callback));
    }
    pub fn on_soundboard_stop_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().soundboard_stop_requested = Some(Box::new(callback));
    }
    pub fn on_channel_exclusive_toggled(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_exclusive_toggled = Some(Box::new(callback));
    }
    pub fn on_exclusive_leave_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().exclusive_leave_requested = Some(Box::new(callback));
    }
    pub fn on_chat_connect_requested(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().chat_connect_requested = Some(Box::new(callback));
    }
    pub fn on_chat_disconnect_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().chat_disconnect_requested = Some(Box::new(callback));
    }
    pub fn on_channel_plugin_requested(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_plugin_requested = Some(Box::new(callback));
    }
    pub fn on_channel_plugin_bypass_toggled(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_plugin_bypass_toggled = Some(Box::new(callback));
    }

    pub fn on_settings_open_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_open_requested = Some(Box::new(callback));
    }
    pub fn on_settings_closed(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_closed = Some(Box::new(callback));
    }
    pub fn on_settings_theme_chosen(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_theme_chosen = Some(Box::new(callback));
    }
    pub fn on_settings_theme_path_changed(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_theme_path_changed = Some(Box::new(callback));
    }
    pub fn on_settings_language_chosen(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_language_chosen = Some(Box::new(callback));
    }
    pub fn on_settings_view_mode_chosen(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_view_mode_chosen = Some(Box::new(callback));
    }
    pub fn on_settings_backup_auto_toggled(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_backup_auto_toggled = Some(Box::new(callback));
    }
    pub fn on_settings_backup_days_changed(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().settings_backup_days_changed = Some(Box::new(callback));
    }
    pub fn on_settings_backup_files_changed(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().settings_backup_files_changed = Some(Box::new(callback));
    }
    pub fn on_settings_diagnostic_wav_toggled(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_diagnostic_wav_toggled = Some(Box::new(callback));
    }
    pub fn on_settings_hotkey_changed(
        &self,
        callback: impl FnMut(SharedString, SharedString) + 'static,
    ) {
        self.data.callbacks.borrow_mut().settings_hotkey_changed = Some(Box::new(callback));
    }
    pub fn on_settings_profile_chosen(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_profile_chosen = Some(Box::new(callback));
    }
    pub fn on_settings_profile_name_edited(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_profile_name_edited = Some(Box::new(callback));
    }
    pub fn on_settings_profile_save_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_profile_save_requested = Some(Box::new(callback));
    }

    pub fn on_settings_channel_shown(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().settings_channel_shown = Some(Box::new(callback));
    }

    pub fn on_settings_monitor_device_changed(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_monitor_device_changed = Some(Box::new(callback));
    }

    pub fn on_settings_stream_device_changed(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_stream_device_changed = Some(Box::new(callback));
    }

    pub fn on_settings_profile_delete_requested(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().settings_profile_delete_requested = Some(Box::new(callback));
    }

    pub fn on_settings_export_path_changed(&self, callback: impl FnMut(SharedString) + 'static) {
        self.data.callbacks.borrow_mut().settings_export_path_changed = Some(Box::new(callback));
    }

    pub fn on_settings_profile_export_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_profile_export_requested = Some(Box::new(callback));
    }

    pub fn on_settings_beta_test_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_beta_test_requested = Some(Box::new(callback));
    }

    pub fn on_settings_update_requested(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().settings_update_requested = Some(Box::new(callback));
    }

    pub fn on_notice_dismissed(&self, callback: impl FnMut() + 'static) {
        self.data.callbacks.borrow_mut().notice_dismissed = Some(Box::new(callback));
    }

    pub fn on_channel_visibility_toggled(&self, callback: impl FnMut(i32) + 'static) {
        self.data.callbacks.borrow_mut().channel_visibility_toggled = Some(Box::new(callback));
    }

    pub fn invoke_settings_open_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_open_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_settings_closed(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_closed.as_mut() {
            cb();
        }
    }
    pub fn invoke_settings_theme_chosen(&self, label: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_theme_chosen.as_mut() {
            cb(label);
        }
    }
    pub fn invoke_settings_theme_path_changed(&self, path: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_theme_path_changed.as_mut() {
            cb(path);
        }
    }
    pub fn invoke_settings_language_chosen(&self, language: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_language_chosen.as_mut() {
            cb(language);
        }
    }
    pub fn invoke_settings_view_mode_chosen(&self, name: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_view_mode_chosen.as_mut() {
            cb(name);
        }
    }
    pub fn invoke_settings_backup_auto_toggled(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_backup_auto_toggled.as_mut() {
            cb();
        }
    }
    pub fn invoke_settings_backup_days_changed(&self, delta: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_backup_days_changed.as_mut() {
            cb(delta);
        }
    }
    pub fn invoke_settings_backup_files_changed(&self, delta: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_backup_files_changed.as_mut() {
            cb(delta);
        }
    }
    pub fn invoke_settings_diagnostic_wav_toggled(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_diagnostic_wav_toggled.as_mut() {
            cb();
        }
    }
    pub fn invoke_settings_hotkey_changed(&self, key: SharedString, binding: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_hotkey_changed.as_mut() {
            cb(key, binding);
        }
    }
    pub fn invoke_settings_profile_chosen(&self, name: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_profile_chosen.as_mut() {
            cb(name);
        }
    }
    pub fn invoke_settings_profile_name_edited(&self, name: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_profile_name_edited.as_mut() {
            cb(name);
        }
    }
    pub fn invoke_settings_profile_save_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_profile_save_requested.as_mut() {
            cb();
        }
    }

    pub fn invoke_settings_channel_shown(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_channel_shown.as_mut() {
            cb(index);
        }
    }

    pub fn invoke_settings_monitor_device_changed(&self, device: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_monitor_device_changed.as_mut() {
            cb(device);
        }
    }

    pub fn invoke_settings_stream_device_changed(&self, device: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_stream_device_changed.as_mut() {
            cb(device);
        }
    }

    pub fn invoke_settings_profile_delete_requested(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_profile_delete_requested.as_mut() {
            cb(index);
        }
    }

    pub fn invoke_settings_export_path_changed(&self, path: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_export_path_changed.as_mut() {
            cb(path);
        }
    }

    pub fn invoke_settings_beta_test_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_beta_test_requested.as_mut() {
            cb();
        }
    }

    pub fn invoke_settings_update_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_update_requested.as_mut() {
            cb();
        }
    }

    pub fn invoke_settings_profile_export_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().settings_profile_export_requested.as_mut() {
            cb();
        }
    }

    pub fn invoke_notice_dismissed(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().notice_dismissed.as_mut() {
            cb();
        }
    }

    pub fn invoke_channel_visibility_toggled(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_visibility_toggled.as_mut() {
            cb(index);
        }
    }

    // -- test invokers ---------------------------------------------------
    pub fn invoke_channel_volume_changed(&self, index: i32, volume: f32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_volume_changed.as_mut() {
            cb(index, volume);
        }
    }
    pub fn invoke_channel_mute_toggled(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_mute_toggled.as_mut() {
            cb(index);
        }
    }
    pub fn invoke_master_volume_changed(&self, bus: &str, volume: f32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().master_volume_changed.as_mut() {
            cb(SharedString::from(bus), volume);
        }
    }
    pub fn invoke_channel_bus_toggled(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_bus_toggled.as_mut() {
            cb(index);
        }
    }
    pub fn invoke_channel_moved(&self, from: i32, to: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_moved.as_mut() {
            cb(from, to);
        }
    }
    pub fn invoke_master_mute_toggled(&self, bus: &str) {
        if let Some(cb) = self.data.callbacks.borrow_mut().master_mute_toggled.as_mut() {
            cb(SharedString::from(bus));
        }
    }
    pub fn invoke_quit_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().quit_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_channel_dsp_requested(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_dsp_requested.as_mut() {
            cb(index);
        }
    }
    pub fn invoke_dsp_stage_toggled(&self, key: SharedString, enabled: bool) {
        if let Some(cb) = self.data.callbacks.borrow_mut().dsp_stage_toggled.as_mut() {
            cb(key, enabled);
        }
    }
    pub fn invoke_dsp_param_changed(&self, key: SharedString, value: f32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().dsp_param_changed.as_mut() {
            cb(key, value);
        }
    }
    pub fn invoke_dsp_eq_band_changed(&self, band: i32, field: SharedString, value: f32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().dsp_eq_band_changed.as_mut() {
            cb(band, field, value);
        }
    }
    pub fn invoke_dsp_reset_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().dsp_reset_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_dsp_commit_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().dsp_commit_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_dsp_closed(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().dsp_closed.as_mut() {
            cb();
        }
    }
    pub fn invoke_soundboard_triggered(&self, clip_id: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().soundboard_triggered.as_mut() {
            cb(clip_id);
        }
    }
    pub fn invoke_soundboard_stop_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().soundboard_stop_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_channel_exclusive_toggled(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_exclusive_toggled.as_mut() {
            cb(index);
        }
    }
    pub fn invoke_exclusive_leave_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().exclusive_leave_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_chat_connect_requested(&self, channel: SharedString) {
        if let Some(cb) = self.data.callbacks.borrow_mut().chat_connect_requested.as_mut() {
            cb(channel);
        }
    }
    pub fn invoke_chat_disconnect_requested(&self) {
        if let Some(cb) = self.data.callbacks.borrow_mut().chat_disconnect_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_channel_plugin_requested(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_plugin_requested.as_mut() {
            cb(index);
        }
    }
    pub fn invoke_channel_plugin_bypass_toggled(&self, index: i32) {
        if let Some(cb) = self.data.callbacks.borrow_mut().channel_plugin_bypass_toggled.as_mut() {
            cb(index);
        }
    }
}

// ---------------------------------------------------------------------------
// Tray icon
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TrayCallbacks {
    show_window: Option<Box<dyn FnMut()>>,
    quit_requested: Option<Box<dyn FnMut()>>,
    toggle_monitor_mute: Option<Box<dyn FnMut()>>,
}

pub struct TrayIcon {
    callbacks: Rc<RefCell<TrayCallbacks>>,
}
impl Clone for TrayIcon {
    fn clone(&self) -> Self {
        Self {
            callbacks: Rc::clone(&self.callbacks),
        }
    }
}

impl TrayIcon {
    /// Creates the tray icon.
    ///
    /// # Errors
    ///
    /// Never fails in the stub; the signature matches Slint.
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            callbacks: Rc::new(RefCell::new(TrayCallbacks::default())),
        })
    }
    pub fn on_show_window(&self, callback: impl FnMut() + 'static) {
        self.callbacks.borrow_mut().show_window = Some(Box::new(callback));
    }
    pub fn on_quit_requested(&self, callback: impl FnMut() + 'static) {
        self.callbacks.borrow_mut().quit_requested = Some(Box::new(callback));
    }
    pub fn on_toggle_monitor_mute(&self, callback: impl FnMut() + 'static) {
        self.callbacks.borrow_mut().toggle_monitor_mute = Some(Box::new(callback));
    }
    pub fn invoke_show_window(&self) {
        if let Some(cb) = self.callbacks.borrow_mut().show_window.as_mut() {
            cb();
        }
    }
    pub fn invoke_quit_requested(&self) {
        if let Some(cb) = self.callbacks.borrow_mut().quit_requested.as_mut() {
            cb();
        }
    }
    pub fn invoke_toggle_monitor_mute(&self) {
        if let Some(cb) = self.callbacks.borrow_mut().toggle_monitor_mute.as_mut() {
            cb();
        }
    }
}

impl ComponentHandle for MainWindow {
    fn as_weak(&self) -> Weak {
        MainWindow::as_weak(self)
    }
    fn clone_strong(&self) -> Self {
        MainWindow::clone(self)
    }
    fn show(&self) -> Result<(), PlatformError> {
        MainWindow::show(self)
    }
    fn hide(&self) -> Result<(), PlatformError> {
        MainWindow::hide(self)
    }
    fn run(&self) -> Result<(), PlatformError> {
        MainWindow::run(self)
    }
}

pub mod stub_generated {
    pub use super::{
        ChannelModel, ClipModel, DspModel, EqBandModel, HiddenChannelModel, MainWindow,
        ProfileEntryModel,
        SettingRowModel, SettingsLabels, SliderModel, StageModel, TrayIcon,
    };
}

// ---------------------------------------------------------------------------
// Headless platform API (mirror of `slint::platform`, used by
// `rm-ui/src/test_platform.rs` under `#[cfg(test)]`)
// ---------------------------------------------------------------------------

pub mod platform {
    use std::rc::Rc;

    #[derive(Debug, Clone, PartialEq)]
    pub enum PlatformError {
        NoPlatform,
        NoEventLoopProvider,
        Unsupported,
        Other(String),
    }

    #[derive(Debug, Clone, PartialEq)]
    pub enum SetPlatformError {
        AlreadySet,
    }

    /// Marker trait for window adapters (real Slint: many required methods).
    pub trait WindowAdapter {}

    /// Mirror of `slint::platform::Platform`.
    pub trait Platform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError>;
    }

    pub fn set_platform(_platform: Box<dyn Platform + 'static>) -> Result<(), SetPlatformError> {
        Ok(())
    }

    pub mod software_renderer {
        use super::WindowAdapter;
        use std::rc::Rc;

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
        pub enum RepaintBufferType {
            #[default]
            NewBuffer,
        }

        /// Mirror of `MinimalSoftwareWindow`.
        #[derive(Default)]
        pub struct MinimalSoftwareWindow;

        impl MinimalSoftwareWindow {
            #[must_use]
            pub fn new(_repaint_buffer_type: RepaintBufferType) -> Rc<Self> {
                Rc::new(Self)
            }
        }

        impl WindowAdapter for MinimalSoftwareWindow {}
    }
}

/// Mirror of Slint's `slint::run_event_loop` (used when starting minimized).
pub fn run_event_loop() -> Result<(), PlatformError> {
    Ok(())
}

/// Mirror of Slint's `include_modules!()` build-script macro.
#[macro_export]
macro_rules! include_modules {
    () => {
        pub use $crate::stub_generated::*;
    };
}
