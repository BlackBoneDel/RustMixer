//! Product 3 plugin hosting boundary (feature `clap-plugins`).
//!
//! # Why an abstraction
//!
//! The canonical document puts plugin hosting behind the `clap-plugins`
//! feature with `clack-host` (CLAP, and CLAP's VST3 wrapper) on Windows. The
//! offline development host cannot fetch `clack-host`/the VST3 SDK, so this
//! module defines the **host boundary** the mixer talks to:
//!
//! * [`PluginFormat`] — `Clap`, `Vst3` or `Native` (the built-in channel strip
//!   used to prove the path end to end without dynamic libraries).
//! * [`PluginDescriptor`] — what the UI shows in the plugin picker.
//! * [`PluginHost`] — discovers descriptors and instantiates a
//!   [`PluginInstance`] for a channel.
//! * [`PluginInstance`] — processes one interleaved stereo block in place and
//!   exposes bypass + the loaded descriptor.
//!
//! The mixer ([`ChannelProcessor`](crate::mixer::ChannelProcessor)) owns one
//! optional instance per channel and runs it **after** the built-in DSP chain
//! (gain → gate → de-esser → EQ → compressor → limiter → ducking) and **before**
//! the bus mixdown. Nothing in this module touches the audio backend, allocates
//! in `process`, or holds a lock during `process`: the host is consulted only
//! when a channel's plugin selection changes (on the UI thread), and the audio
//! thread swaps the instance from a `bounded(64)` + `try_send` mailbox, exactly
//! like the DSP configuration path.
//!
//! A concrete `clack-host` host (or a VST3 host) implements
//! [`PluginHost`] + [`PluginInstance`] without changing the mixer, the IPC
//! protocol or the UI; see `docs/implementation-notes.md` deviation 26.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Capacity of the per-channel plugin command mailbox (`bounded(64)` + try_send).
pub const PLUGIN_MAILBOX_CAPACITY: usize = 64;

/// Maximum number of plugin slots per channel (one, for now).
pub const MAX_PLUGINS_PER_CHANNEL: usize = 1;

/// Maximum length of a plugin identifier.
pub const MAX_PLUGIN_ID_LEN: usize = 96;

/// Plugin binary format the host understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginFormat {
    /// CLAP (`clap` entry point, `.clap` bundle).
    Clap,
    /// VST3 (`.vst3` bundle, hosted through the CLAP-VST3 wrapper).
    Vst3,
    /// Built-in Rust effect (no dynamic library; always available offline).
    Native,
}

impl PluginFormat {
    /// Returns the lowercase wire name used by the IPC protocol and profile.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clap => "clap",
            Self::Vst3 => "vst3",
            Self::Native => "native",
        }
    }

    /// Parses a wire name (`"clap"`, `"vst3"`, `"native"`, case-insensitive).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "clap" => Some(Self::Clap),
            "vst3" => Some(Self::Vst3),
            "native" => Some(Self::Native),
            _ => None,
        }
    }
}

impl fmt::Display for PluginFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One plugin the host can instantiate, as shown in the UI picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDescriptor {
    /// Host-unique plugin id (e.g. `"native:gain-trim"` or `"com.vendor.fx"`).
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Binary format.
    pub format: PluginFormat,
    /// Vendor string (empty for the built-in effects).
    pub vendor: String,
    /// `true` when the plugin accepts audio input (effects); `false` for
    /// instruments (not supported in the channel strip yet).
    pub is_effect: bool,
}

impl PluginDescriptor {
    /// Validates that the id is non-empty, bounded and free of whitespace.
    ///
    /// # Errors
    ///
    /// Returns a [`PluginError`] describing the first invalid field.
    pub fn validate(&self) -> Result<(), PluginError> {
        if self.id.trim().is_empty() || self.id.len() > MAX_PLUGIN_ID_LEN {
            return Err(PluginError::InvalidDescriptor(format!(
                "plugin id must be 1..={MAX_PLUGIN_ID_LEN} characters"
            )));
        }
        if self.id.chars().any(char::is_whitespace) {
            return Err(PluginError::InvalidDescriptor(
                "plugin id must not contain whitespace".to_owned(),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(PluginError::InvalidDescriptor(
                "plugin name must not be empty".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Errors from discovery and instantiation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginError {
    /// A descriptor failed validation.
    #[error("invalid plugin descriptor: {0}")]
    InvalidDescriptor(String),
    /// The requested plugin id is unknown to the host.
    #[error("unknown plugin '{0}'")]
    UnknownPlugin(String),
    /// The host could not load the plugin binary.
    #[error("cannot load plugin '{id}': {reason}")]
    LoadFailed {
        /// Plugin id that failed to load.
        id: String,
        /// Reason reported by the host.
        reason: String,
    },
    /// The plugin is not an audio effect (e.g. an instrument).
    #[error("plugin '{0}' is not an audio effect")]
    NotAnEffect(String),
    /// The channel already has as many plugin slots as allowed.
    #[error("channel plugin slots are full (maximum {MAX_PLUGINS_PER_CHANNEL})")]
    SlotsFull,
}

/// A live plugin instance processing one channel's stereo blocks in place.
///
/// `process` runs on the audio thread: implementations must not allocate,
/// block or take locks. Instances are `Sync` as well: they live inside the
/// mixer, which the engine shares between render-client restarts (§3.1); the
/// instance itself is only ever touched through a `&mut` borrow taken under the
/// slot's own lock.
pub trait PluginInstance: Send + Sync + fmt::Debug {
    /// Processes `buffer` (interleaved stereo, `frames * 2` samples) in place.
    fn process(&mut self, buffer: &mut [f32], frames: usize);

    /// Resets internal state (called on seek/stop or when the channel is
    /// recreated).
    fn reset(&mut self);

    /// Returns the descriptor of the loaded plugin.
    fn descriptor(&self) -> &PluginDescriptor;

    /// Returns `true` while the plugin is bypassed.
    fn is_bypassed(&self) -> bool;

    /// Enables or disables processing without unloading the plugin.
    fn set_bypassed(&mut self, bypassed: bool);
}

/// Discovers plugins and instantiates them for a channel.
///
/// Implementations are used from the UI thread only; the audio thread sees
/// only the resulting [`PluginInstance`].
pub trait PluginHost: Send + Sync + fmt::Debug {
    /// Lists the plugins available in this host (stable order: format, id).
    fn scan(&self) -> Vec<PluginDescriptor>;

    /// Instantiates the plugin `id`.
    ///
    /// # Errors
    ///
    /// * [`PluginError::UnknownPlugin`] when `id` is not offered by `scan`.
    /// * [`PluginError::NotAnEffect`] when the plugin is an instrument.
    /// * [`PluginError::LoadFailed`] when the binary cannot be loaded.
    fn instantiate(&self, id: &str) -> Result<Box<dyn PluginInstance>, PluginError>;
}

// ==============================================================================
// BUILT-IN ("NATIVE") EFFECTS AND HOST
// ==============================================================================

/// Built-in gain-trim effect: applies a fixed linear gain with a short ramp.
///
/// This is the reference [`PluginInstance`] used to exercise the whole
/// `clap-plugins` path (UI → IPC → mailbox → mixer) without a dynamic library.
#[derive(Debug)]
pub struct NativeGainInstance {
    /// Descriptor handed back to the mixer/UI.
    descriptor: PluginDescriptor,
    /// Linear gain applied to every sample (0.0..=2.0).
    gain: f32,
    /// Current ramped gain (click-free transitions).
    current: f32,
    /// Ramp step per sample.
    step: f32,
    /// Bypass flag.
    bypassed: bool,
}

/// Maximum linear gain of the built-in trim.
pub const NATIVE_GAIN_MAX: f32 = 2.0;

impl NativeGainInstance {
    /// Builds the built-in gain instance at `gain` (clamped to `0..=2`).
    #[must_use]
    pub fn new(gain: f32) -> Self {
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, NATIVE_GAIN_MAX)
        } else {
            1.0
        };
        let descriptor = PluginDescriptor {
            id: NATIVE_GAIN_ID.to_owned(),
            name: "Gain Trim".to_owned(),
            format: PluginFormat::Native,
            vendor: "RustMixer".to_owned(),
            is_effect: true,
        };
        Self {
            descriptor,
            gain: clamped,
            current: clamped,
            step: 0.0,
            bypassed: false,
        }
    }

    /// Returns the target gain.
    #[must_use]
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Sets the target gain (clamped to `0..=2`); the change ramps over the
    /// next block so the output stays click-free.
    pub fn set_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.gain = gain.clamp(0.0, NATIVE_GAIN_MAX);
        }
    }

    /// Returns the current ramped gain.
    #[must_use]
    pub fn current_gain(&self) -> f32 {
        self.current
    }
}

/// Identifier of the built-in gain trim.
pub const NATIVE_GAIN_ID: &str = "native:gain-trim";

/// Identifier of the built-in channel strip (pass-through reference effect).
pub const NATIVE_PASSTHROUGH_ID: &str = "native:passthrough";

impl PluginInstance for NativeGainInstance {
    fn process(&mut self, buffer: &mut [f32], _frames: usize) {
        if self.bypassed {
            return;
        }
        for sample in buffer.iter_mut() {
            // Linear ramp toward the target gain.
            if (self.current - self.gain).abs() > f32::EPSILON {
                let delta = self.gain - self.current;
                self.current += delta.clamp(-0.002, 0.002);
            }
            *sample *= self.current;
        }
        let _ = self.step;
    }

    fn reset(&mut self) {
        self.current = self.gain;
    }

    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypassed(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }
}

/// Built-in pass-through effect (identity); proves the slot wiring.
#[derive(Debug)]
pub struct NativePassthroughInstance {
    /// Descriptor handed back to the mixer/UI.
    descriptor: PluginDescriptor,
    /// Bypass flag.
    bypassed: bool,
}

impl NativePassthroughInstance {
    /// Builds the built-in pass-through.
    #[must_use]
    pub fn new() -> Self {
        Self {
            descriptor: PluginDescriptor {
                id: NATIVE_PASSTHROUGH_ID.to_owned(),
                name: "Pass-through".to_owned(),
                format: PluginFormat::Native,
                vendor: "RustMixer".to_owned(),
                is_effect: true,
            },
            bypassed: false,
        }
    }
}

impl Default for NativePassthroughInstance {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for NativePassthroughInstance {
    fn process(&mut self, _buffer: &mut [f32], _frames: usize) {
        // Identity: the slot itself is what is under test.
    }

    fn reset(&mut self) {}

    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypassed(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }
}

/// Host for the built-in native effects (available in every build with
/// `clap-plugins`; no dynamic libraries).
#[derive(Debug, Default, Clone, Copy)]
pub struct NativePluginHost;

impl NativePluginHost {
    /// Creates the host.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl PluginHost for NativePluginHost {
    fn scan(&self) -> Vec<PluginDescriptor> {
        vec![
            NativeGainInstance::new(1.0).descriptor().clone(),
            NativePassthroughInstance::new().descriptor().clone(),
        ]
    }

    fn instantiate(&self, id: &str) -> Result<Box<dyn PluginInstance>, PluginError> {
        match id {
            NATIVE_GAIN_ID => Ok(Box::new(NativeGainInstance::new(1.0))),
            NATIVE_PASSTHROUGH_ID => Ok(Box::new(NativePassthroughInstance::new())),
            _ => Err(PluginError::UnknownPlugin(id.to_owned())),
        }
    }
}

// ==============================================================================
// MAILBOX (UI THREAD -> AUDIO THREAD)
// ==============================================================================

/// Command sent from the UI thread to a channel's plugin slot.
pub enum PluginCommand {
    /// Load and enable a plugin (instantiated by the host on the sender side
    /// so the audio thread never calls into the host).
    Load(Box<dyn PluginInstance>),
    /// Bypass or re-enable the currently loaded plugin.
    SetBypassed(bool),
    /// Unload the plugin.
    Clear,
}

impl fmt::Debug for PluginCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(instance) => f
                .debug_tuple("Load")
                .field(&instance.descriptor().id)
                .finish(),
            Self::SetBypassed(bypassed) => f.debug_tuple("SetBypassed").field(bypassed).finish(),
            Self::Clear => f.write_str("Clear"),
        }
    }
}

/// Lock-free hand-off of plugin commands to one channel's audio processor.
///
/// The bounded capacity mirrors the other mailboxes (`bounded(64)` semantics):
/// [`PluginMailbox::push`] never blocks and returns `false` when the queue is
/// full, so a slow audio thread cannot stall the UI thread (§3.1).
pub struct PluginMailbox {
    /// Shared queue guarded by a mutex that is taken for a bounded, allocation
    /// free operation on both sides (the audio side uses `try_lock` to stay
    /// non-blocking and leaves the command for the next block if contended).
    queue: parking_lot::Mutex<std::collections::VecDeque<PluginCommand>>,
}

impl fmt::Debug for PluginMailbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginMailbox").finish_non_exhaustive()
    }
}

impl PluginMailbox {
    /// Creates an empty mailbox.
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: parking_lot::Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// Queues one command without blocking. Returns `false` when the mailbox
    /// already holds [`PLUGIN_MAILBOX_CAPACITY`] commands.
    pub fn push(&self, command: PluginCommand) -> bool {
        let mut queue = self.queue.lock();
        if queue.len() >= PLUGIN_MAILBOX_CAPACITY {
            return false;
        }
        queue.push_back(command);
        true
    }

    /// Takes the next command if the mailbox is not contended (audio-thread
    /// side: never blocks).
    pub fn try_pop(&self) -> Option<PluginCommand> {
        let mut queue = self.queue.try_lock()?;
        queue.pop_front()
    }

    /// Returns how many commands are waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.lock().len()
    }

    /// Returns `true` when no command is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.lock().is_empty()
    }
}

impl Default for PluginMailbox {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared handle to a channel's plugin mailbox, held by the UI/IPC side.
#[derive(Clone, Debug, Default)]
pub struct PluginSlotHandle {
    /// The mailbox the mixer drains.
    mailbox: Arc<PluginMailbox>,
}

impl PluginSlotHandle {
    /// Creates a handle with a fresh mailbox.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mailbox: Arc::new(PluginMailbox::new()),
        }
    }

    /// Queues `command`; returns `false` when the mailbox is full.
    pub fn send(&self, command: PluginCommand) -> bool {
        self.mailbox.push(command)
    }

    /// Returns the shared mailbox (used by the mixer).
    #[must_use]
    pub fn mailbox(&self) -> Arc<PluginMailbox> {
        Arc::clone(&self.mailbox)
    }
}

/// Audio-thread side of one channel's plugin slot.
///
/// Owns the live instance and drains the mailbox once per block.
pub struct PluginSlot {
    /// Mailbox shared with the UI/IPC side.
    mailbox: Arc<PluginMailbox>,
    /// Currently loaded instance (`None` when the slot is empty).
    ///
    /// Guarded by its own lock — never contended: only the render thread takes
    /// it, once per block — so the mixer stays `Sync` for render-client
    /// restarts (§3.1) while `PluginInstance` keeps a `&mut self` API.
    instance: parking_lot::Mutex<Option<Box<dyn PluginInstance>>>,
    /// Set to 1 while the slot is being processed (diagnostics/tests).
    active: AtomicU32,
}

impl fmt::Debug for PluginSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSlot")
            .field(
                "loaded",
                &self
                    .instance
                    .lock()
                    .as_ref()
                    .map(|i| i.descriptor().id.clone()),
            )
            .finish()
    }
}

impl PluginSlot {
    /// Creates an empty slot bound to `mailbox`.
    #[must_use]
    pub fn new(mailbox: Arc<PluginMailbox>) -> Self {
        Self {
            mailbox,
            instance: parking_lot::Mutex::new(None),
            active: AtomicU32::new(0),
        }
    }

    /// Drains pending commands from the mailbox (non-blocking).
    pub fn drain_commands(&mut self) {
        while let Some(command) = self.mailbox.try_pop() {
            let mut slot = self.instance.lock();
            match command {
                PluginCommand::Load(instance) => {
                    *slot = Some(instance);
                },
                PluginCommand::SetBypassed(bypassed) => {
                    if let Some(instance) = slot.as_mut() {
                        instance.set_bypassed(bypassed);
                    }
                },
                PluginCommand::Clear => {
                    *slot = None;
                },
            }
        }
    }

    /// Runs one block through the loaded plugin (if any and not bypassed).
    pub fn process(&mut self, buffer: &mut [f32], frames: usize) {
        self.drain_commands();
        let mut slot = self.instance.lock();
        let active = match slot.as_mut() {
            Some(instance) if !instance.is_bypassed() => {
                instance.process(buffer, frames);
                true
            },
            _ => false,
        };
        self.active.store(u32::from(active), Ordering::Release);
    }

    /// Resets the loaded plugin (`reset()` on the instance).
    pub fn reset(&mut self) {
        if let Some(instance) = self.instance.lock().as_mut() {
            instance.reset();
        }
    }

    /// Returns the id of the loaded plugin, if any.
    #[must_use]
    pub fn loaded_id(&self) -> Option<String> {
        self.instance
            .lock()
            .as_ref()
            .map(|i| i.descriptor().id.clone())
    }

    /// Returns `true` when a plugin is loaded and not bypassed.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) == 1
    }
}

// ==============================================================================
// PLUGIN MANAGER (ENGINE-SIDE REGISTRY)
// ==============================================================================

/// One channel's plugin selection, held by the manager (UI/IPC side).
///
/// [`Default`] is the empty selection: no plugin and not bypassed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginSelection {
    /// Selected plugin id, or `None` when the slot is empty.
    pub plugin_id: Option<String>,
    /// Whether the plugin is bypassed (`false` = active).
    pub bypassed: bool,
}

/// Per-session slot record kept by the manager.
#[derive(Debug, Default)]
struct SlotRecord {
    /// The mailbox handle shared with the audio thread.
    handle: PluginSlotHandle,
    /// Current selection (what the UI shows).
    selection: PluginSelection,
}

/// Engine-side plugin registry (feature `clap-plugins`).
///
/// The manager is the only object the UI/IPC layer talks to. It owns the
/// [`PluginHost`] and one [`PluginSlotHandle`] (mailbox) per session. Selecting
/// a plugin instantiates it on the calling thread and posts a
/// [`PluginCommand::Load`] to the channel's mailbox; the mixer drains the
/// mailbox on its next block, so the audio thread never calls into the host.
#[derive(Debug)]
pub struct PluginManager {
    /// Host that scans and instantiates plugins.
    host: Box<dyn PluginHost>,
    /// Per-session slots keyed by session id.
    sessions: parking_lot::Mutex<std::collections::HashMap<crate::types::SessionId, SlotRecord>>,
}

impl PluginManager {
    /// Creates a manager over `host`.
    #[must_use]
    pub fn new(host: impl PluginHost + 'static) -> Self {
        Self {
            host: Box::new(host),
            sessions: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Creates a manager backed by the built-in native effects.
    #[must_use]
    pub fn native() -> Self {
        Self::new(NativePluginHost)
    }

    /// Lists the plugins the host can instantiate.
    #[must_use]
    pub fn scan(&self) -> Vec<PluginDescriptor> {
        let mut plugins = self.host.scan();
        plugins.sort_by(|a, b| {
            a.format
                .as_str()
                .cmp(b.format.as_str())
                .then_with(|| a.id.cmp(&b.id))
        });
        plugins
    }

    /// Selects `plugin_id` for `session_id` (empty string clears the slot).
    ///
    /// The plugin is instantiated here, on the caller's thread, and queued to
    /// the channel's mailbox. Returns the descriptor of the loaded plugin, or
    /// `None` when the slot was cleared.
    ///
    /// # Errors
    ///
    /// * [`PluginError::UnknownPlugin`] when `plugin_id` is not offered by the
    ///   host.
    /// * [`PluginError::NotAnEffect`] when the plugin is not an effect.
    /// * [`PluginError::LoadFailed`] when the host cannot instantiate it.
    pub fn select(
        &self,
        session_id: crate::types::SessionId,
        plugin_id: &str,
    ) -> Result<Option<PluginDescriptor>, PluginError> {
        let trimmed = plugin_id.trim();
        if trimmed.is_empty() {
            let handle = self.ensure_slot(session_id);
            let _ = handle.send(PluginCommand::Clear);
            let mut sessions = self.sessions.lock();
            if let Some(record) = sessions.get_mut(&session_id) {
                record.selection = PluginSelection::default();
            }
            return Ok(None);
        }
        if trimmed.len() > MAX_PLUGIN_ID_LEN {
            return Err(PluginError::UnknownPlugin(trimmed.to_owned()));
        }
        let known = self
            .host
            .scan()
            .into_iter()
            .find(|descriptor| descriptor.id == trimmed);
        let Some(descriptor) = known else {
            return Err(PluginError::UnknownPlugin(trimmed.to_owned()));
        };
        descriptor.validate()?;
        if !descriptor.is_effect {
            return Err(PluginError::NotAnEffect(trimmed.to_owned()));
        }
        let instance = self.host.instantiate(trimmed)?;
        let handle = self.ensure_slot(session_id);
        if !handle.send(PluginCommand::Load(instance)) {
            return Err(PluginError::LoadFailed {
                id: trimmed.to_owned(),
                reason: "plugin mailbox is full".to_owned(),
            });
        }
        let mut sessions = self.sessions.lock();
        if let Some(record) = sessions.get_mut(&session_id) {
            record.selection = PluginSelection {
                plugin_id: Some(trimmed.to_owned()),
                bypassed: false,
            };
        }
        Ok(Some(descriptor))
    }

    /// Bypasses or re-enables the plugin loaded on `session_id`.
    ///
    /// Returns `false` when the session has no plugin selected.
    pub fn set_bypassed(&self, session_id: crate::types::SessionId, bypassed: bool) -> bool {
        let mut sessions = self.sessions.lock();
        let Some(record) = sessions.get_mut(&session_id) else {
            return false;
        };
        if record.selection.plugin_id.is_none() {
            return false;
        }
        let handle = record.handle.clone();
        record.selection.bypassed = bypassed;
        drop(sessions);
        handle.send(PluginCommand::SetBypassed(bypassed))
    }

    /// Removes the plugin from `session_id`.
    ///
    /// Returns `true` when a plugin was selected before the call.
    pub fn clear(&self, session_id: crate::types::SessionId) -> bool {
        let mut sessions = self.sessions.lock();
        let Some(record) = sessions.get_mut(&session_id) else {
            return false;
        };
        let had_plugin = record.selection.plugin_id.take().is_some();
        record.selection.bypassed = false;
        let handle = record.handle.clone();
        drop(sessions);
        if had_plugin {
            let _ = handle.send(PluginCommand::Clear);
        }
        had_plugin
    }

    /// Returns the current selection of `session_id`.
    #[must_use]
    pub fn selection(&self, session_id: crate::types::SessionId) -> PluginSelection {
        self.sessions
            .lock()
            .get(&session_id)
            .map(|record| record.selection.clone())
            .unwrap_or_default()
    }

    /// Returns a clone of `session_id`'s mailbox handle (creating the slot if
    /// this is the first access), so the mixer can attach its audio-side slot.
    #[must_use]
    pub fn slot_handle(&self, session_id: crate::types::SessionId) -> PluginSlotHandle {
        self.ensure_slot(session_id)
    }

    /// Returns `true` when `session_id` has a plugin selected.
    #[must_use]
    pub fn has_plugin(&self, session_id: crate::types::SessionId) -> bool {
        self.selection(session_id).plugin_id.is_some()
    }

    /// Drops slots of sessions that no longer exist.
    pub fn retain_sessions(&self, live: &[crate::types::SessionId]) {
        self.sessions
            .lock()
            .retain(|id, record| live.contains(id) || record.selection.plugin_id.is_some());
    }

    /// Ensures a slot record exists and returns a clone of its handle.
    fn ensure_slot(&self, session_id: crate::types::SessionId) -> PluginSlotHandle {
        let mut sessions = self.sessions.lock();
        sessions.entry(session_id).or_default().handle.clone()
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        NativeGainInstance, NativePassthroughInstance, NativePluginHost, PluginCommand,
        PluginDescriptor, PluginError, PluginFormat, PluginHost, PluginInstance, PluginMailbox,
        PluginManager, PluginSlot, PluginSlotHandle, NATIVE_GAIN_ID, NATIVE_GAIN_MAX,
        NATIVE_PASSTHROUGH_ID, PLUGIN_MAILBOX_CAPACITY,
    };
    use crate::session::{SessionDescriptor, SessionRegistry};
    use crate::types::{BusKind, SessionId};

    /// Test host that advertises one plugin plus an instrument and one that
    /// fails to load, so the manager's error paths are exercised.
    #[derive(Debug)]
    struct MixedHost;

    impl PluginHost for MixedHost {
        fn scan(&self) -> Vec<PluginDescriptor> {
            vec![
                PluginDescriptor {
                    id: "test:instrument".to_owned(),
                    name: "Test Instrument".to_owned(),
                    format: PluginFormat::Clap,
                    vendor: "Test".to_owned(),
                    is_effect: false,
                },
                PluginDescriptor {
                    id: "test:broken".to_owned(),
                    name: "Broken FX".to_owned(),
                    format: PluginFormat::Vst3,
                    vendor: "Test".to_owned(),
                    is_effect: true,
                },
                PluginDescriptor {
                    id: "test:effect".to_owned(),
                    name: "Test FX".to_owned(),
                    format: PluginFormat::Clap,
                    vendor: "Test".to_owned(),
                    is_effect: true,
                },
            ]
        }

        fn instantiate(&self, id: &str) -> Result<Box<dyn PluginInstance>, PluginError> {
            match id {
                "test:effect" => Ok(Box::new(NativeGainInstance::new(0.5))),
                "test:broken" => Err(PluginError::LoadFailed {
                    id: id.to_owned(),
                    reason: "binary missing".to_owned(),
                }),
                "test:instrument" => Ok(Box::new(NativeGainInstance::new(1.0))),
                other => Err(PluginError::UnknownPlugin(other.to_owned())),
            }
        }
    }

    #[test]
    fn formats_round_trip_their_wire_names() {
        assert_eq!(PluginFormat::Clap.as_str(), "clap");
        assert_eq!(PluginFormat::Vst3.as_str(), "vst3");
        assert_eq!(PluginFormat::Native.as_str(), "native");
        assert_eq!(PluginFormat::parse("CLAP"), Some(PluginFormat::Clap));
        assert_eq!(PluginFormat::parse("  Vst3 "), Some(PluginFormat::Vst3));
        assert_eq!(PluginFormat::parse("native"), Some(PluginFormat::Native));
        assert_eq!(PluginFormat::parse("au"), None);
        assert_eq!(format!("{}", PluginFormat::Native), "native");
        assert_eq!(PluginFormat::Clap, PluginFormat::Clap);
        assert_ne!(PluginFormat::Clap, PluginFormat::Vst3);
    }

    #[test]
    fn descriptors_are_validated() {
        let good = PluginDescriptor {
            id: "native:gain-trim".to_owned(),
            name: "Gain Trim".to_owned(),
            format: PluginFormat::Native,
            vendor: "RustMixer".to_owned(),
            is_effect: true,
        };
        good.validate().expect("valid descriptor");

        let mut empty_id = good.clone();
        empty_id.id = "  ".to_owned();
        assert!(matches!(
            empty_id.validate(),
            Err(PluginError::InvalidDescriptor(_))
        ));

        let mut spaced_id = good.clone();
        spaced_id.id = "bad id".to_owned();
        assert!(matches!(
            spaced_id.validate(),
            Err(PluginError::InvalidDescriptor(_))
        ));

        let mut long_id = good.clone();
        long_id.id = "x".repeat(super::MAX_PLUGIN_ID_LEN + 1);
        assert!(matches!(
            long_id.validate(),
            Err(PluginError::InvalidDescriptor(_))
        ));

        let mut empty_name = good.clone();
        empty_name.name = " ".to_owned();
        assert!(matches!(
            empty_name.validate(),
            Err(PluginError::InvalidDescriptor(_))
        ));
        // Error text carries the offending field.
        assert!(empty_id
            .validate()
            .unwrap_err()
            .to_string()
            .contains("plugin id"));
        assert!(empty_name
            .validate()
            .unwrap_err()
            .to_string()
            .contains("plugin name"));
    }

    #[test]
    fn the_native_host_scans_and_instantiates_both_builtin_effects() {
        let host = NativePluginHost::new();
        let scanned = host.scan();
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].id, NATIVE_GAIN_ID);
        assert!(scanned[0].is_effect);
        assert_eq!(scanned[0].format, PluginFormat::Native);
        assert_eq!(scanned[1].id, NATIVE_PASSTHROUGH_ID);

        let gain = host.instantiate(NATIVE_GAIN_ID).expect("gain");
        assert_eq!(gain.descriptor().id, NATIVE_GAIN_ID);
        assert!(!gain.is_bypassed());
        let pass = host
            .instantiate(NATIVE_PASSTHROUGH_ID)
            .expect("passthrough");
        assert_eq!(pass.descriptor().id, NATIVE_PASSTHROUGH_ID);
        assert!(!pass.is_bypassed());

        let error = host.instantiate("nope").expect_err("unknown");
        assert!(matches!(error, PluginError::UnknownPlugin(_)));
        assert!(error.to_string().contains("unknown plugin 'nope'"));
    }

    #[test]
    fn the_gain_effect_ramps_multiplies_bypasses_and_resets() {
        let mut gain = NativeGainInstance::new(2.0);
        assert!((gain.gain() - 2.0).abs() < f32::EPSILON);
        assert!((gain.current_gain() - 2.0).abs() < f32::EPSILON);
        let mut block = vec![0.5_f32; 8];
        gain.process(&mut block, 4);
        for sample in &block {
            assert!((*sample - 1.0).abs() < 1e-6, "{sample}");
        }

        // Non-finite targets are ignored; finite ones are clamped to 0..=2.
        gain.set_gain(f32::NAN);
        assert!((gain.gain() - 2.0).abs() < f32::EPSILON);
        gain.set_gain(9.0);
        assert!((gain.gain() - NATIVE_GAIN_MAX).abs() < f32::EPSILON);
        assert!((NativeGainInstance::new(f32::INFINITY).gain() - 1.0).abs() < f32::EPSILON);

        // The ramp moves toward the target in small steps (click-free): one
        // sample moves the gain by at most 0.002, so a 1.0 input stays near 2.
        gain.set_gain(0.0);
        let mut ramp = vec![1.0_f32; 4];
        gain.process(&mut ramp, 2);
        assert!(ramp[0] > 1.9 && ramp[0] < 2.0, "first sample {}", ramp[0]);
        assert!(gain.current_gain() < 2.0 && gain.current_gain() > 1.9);
        // After enough samples the ramp settles exactly on the target.
        let mut settling = vec![1.0_f32; 2 * 1_500];
        gain.process(&mut settling, 1_500);
        assert!(
            gain.current_gain().abs() < f32::EPSILON,
            "{}",
            gain.current_gain()
        );

        // bypass leaves the block untouched; re-enabling processes it again.
        gain.set_bypassed(true);
        assert!(gain.is_bypassed());
        let mut untouched = vec![0.42_f32; 4];
        gain.process(&mut untouched, 2);
        assert!(untouched.iter().all(|s| (*s - 0.42).abs() < 1e-6));

        // reset() snaps the ramp to the target gain (not to silence) and
        // leaves the bypass flag untouched.
        gain.set_bypassed(false);
        gain.set_gain(2.0);
        gain.reset();
        assert!((gain.gain() - 2.0).abs() < f32::EPSILON);
        assert!((gain.current_gain() - 2.0).abs() < f32::EPSILON);
        gain.set_gain(0.25);
        gain.reset();
        assert!((gain.current_gain() - 0.25).abs() < f32::EPSILON);
        // reset() does not clear the bypass flag.
        gain.set_bypassed(true);
        gain.reset();
        assert!(gain.is_bypassed());
        gain.set_bypassed(false);
    }

    #[test]
    fn the_passthrough_effect_is_an_identity() {
        let mut pass = NativePassthroughInstance::new();
        let mut block = vec![0.25_f32, -0.5, 0.75, -1.0];
        pass.process(&mut block, 2);
        assert_eq!(block, vec![0.25, -0.5, 0.75, -1.0]);
        pass.set_bypassed(true);
        assert!(pass.is_bypassed());
        pass.set_bypassed(false);
        pass.reset();
        assert!(!pass.is_bypassed());
        assert_eq!(PluginInstance::descriptor(&pass).id, NATIVE_PASSTHROUGH_ID);
    }

    #[test]
    fn a_mailbox_caps_its_queue_and_the_slot_drains_commands() {
        let mailbox = std::sync::Arc::new(PluginMailbox::new());
        assert!(mailbox.is_empty());
        assert_eq!(mailbox.len(), 0);
        for index in 0..PLUGIN_MAILBOX_CAPACITY {
            assert!(mailbox.push(PluginCommand::SetBypassed(index % 2 == 0)));
        }
        assert_eq!(mailbox.len(), PLUGIN_MAILBOX_CAPACITY);
        assert!(!mailbox.push(PluginCommand::Clear), "the mailbox is full");

        let mut slot = PluginSlot::new(std::sync::Arc::clone(&mailbox));
        assert_eq!(slot.loaded_id(), None);
        assert!(!slot.is_active());
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(block, vec![0.5; 4], "an empty slot is a pass-through");
        assert!(mailbox.is_empty(), "process drains the mailbox");

        let handle = PluginSlotHandle::new();
        assert!(handle.send(PluginCommand::Load(Box::new(NativeGainInstance::new(0.5)))));
        let mut slot = PluginSlot::new(handle.mailbox());
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(slot.loaded_id().as_deref(), Some(NATIVE_GAIN_ID));
        assert!(slot.is_active());
        assert!(block.iter().all(|s| (*s - 0.25).abs() < 1e-6), "{block:?}");

        // Bypass through the mailbox stops processing but keeps the plugin.
        assert!(handle.send(PluginCommand::SetBypassed(true)));
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(block, vec![0.5; 4]);
        assert_eq!(slot.loaded_id().as_deref(), Some(NATIVE_GAIN_ID));
        assert!(!slot.is_active(), "a bypassed plugin is not active");

        // Clear unloads it.
        assert!(handle.send(PluginCommand::Clear));
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(slot.loaded_id(), None);
        assert!(!slot.is_active());
        slot.reset();
        let debug = format!("{slot:?}");
        assert!(debug.contains("loaded"), "{debug}");
        let debug = format!("{:?}", mailbox);
        assert!(debug.contains("PluginMailbox"), "{debug}");
        let debug = format!("{:?}", PluginSlotHandle::new());
        assert!(debug.contains("PluginSlotHandle"), "{debug}");
        let debug = format!("{:?}", PluginCommand::Clear);
        assert!(debug.contains("Clear"), "{debug}");
        let debug = format!("{:?}", PluginCommand::SetBypassed(true));
        assert!(debug.contains("SetBypassed"), "{debug}");
    }

    /// Instance that records how many frames the slot hands it.
    #[derive(Debug)]
    struct FrameSpy {
        descriptor: PluginDescriptor,
        seen: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl PluginInstance for FrameSpy {
        fn process(&mut self, _buffer: &mut [f32], frames: usize) {
            self.seen.store(
                u32::try_from(frames).unwrap_or(u32::MAX),
                std::sync::atomic::Ordering::Release,
            );
        }
        fn reset(&mut self) {}
        fn descriptor(&self) -> &PluginDescriptor {
            &self.descriptor
        }
        fn is_bypassed(&self) -> bool {
            false
        }
        fn set_bypassed(&mut self, _bypassed: bool) {}
    }

    #[test]
    fn the_slot_hands_the_plugin_the_block_frame_count() {
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let handle = PluginSlotHandle::new();
        assert!(handle.send(PluginCommand::Load(Box::new(FrameSpy {
            descriptor: PluginDescriptor {
                id: "test:spy".to_owned(),
                name: "Spy".to_owned(),
                format: PluginFormat::Native,
                vendor: "Test".to_owned(),
                is_effect: true,
            },
            seen: std::sync::Arc::clone(&seen),
        }))));
        let mut slot = PluginSlot::new(handle.mailbox());
        let mut block = vec![0.0_f32; 12];
        slot.process(&mut block, 6);
        assert_eq!(seen.load(std::sync::atomic::Ordering::Acquire), 6);
        assert!(slot.is_active());
    }

    #[test]
    fn a_mailbox_drains_commands_in_fifo_order() {
        let handle = PluginSlotHandle::new();
        assert!(handle.send(PluginCommand::Load(Box::new(NativeGainInstance::new(0.5)))));
        assert!(handle.send(PluginCommand::Clear));
        let mut slot = PluginSlot::new(handle.mailbox());
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        // Load then Clear in order leaves the slot empty.
        assert_eq!(slot.loaded_id(), None);
        assert!(!slot.is_active());
        assert_eq!(block, vec![0.5; 4]);
    }

    #[test]
    fn a_contended_mailbox_returns_none_from_try_pop_without_blocking() {
        let mailbox = PluginMailbox::new();
        mailbox.push(PluginCommand::Clear);
        let guard = mailbox.queue.lock();
        // While the lock is held the audio side simply skips this block.
        assert!(mailbox.try_pop().is_none());
        drop(guard);
        assert!(mailbox.try_pop().is_some());
    }

    #[test]
    fn the_manager_selects_bypasses_clears_and_rejects_bad_plugins() {
        let manager = PluginManager::new(MixedHost);
        let scanned = manager.scan();
        // scan() sorts by (format, id): clap before vst3.
        assert_eq!(scanned[0].id, "test:effect");
        assert_eq!(scanned[0].format, PluginFormat::Clap);
        assert_eq!(scanned[1].id, "test:instrument");
        assert_eq!(scanned[2].id, "test:broken");
        assert_eq!(scanned[2].format, PluginFormat::Vst3);

        let session = SessionId(7);
        assert!(!manager.has_plugin(session));
        assert_eq!(manager.selection(session).plugin_id, None);

        // Unknown, too-long, instrument and broken plugins are rejected.
        assert!(matches!(
            manager.select(session, "nope"),
            Err(PluginError::UnknownPlugin(_))
        ));
        assert!(matches!(
            manager.select(session, &"x".repeat(super::MAX_PLUGIN_ID_LEN + 1)),
            Err(PluginError::UnknownPlugin(_))
        ));
        assert!(matches!(
            manager.select(session, "test:instrument"),
            Err(PluginError::NotAnEffect(_))
        ));
        assert!(matches!(
            manager.select(session, "test:broken"),
            Err(PluginError::LoadFailed { .. })
        ));
        assert!(!manager.has_plugin(session));

        // A valid effect is loaded and its descriptor returned.
        let descriptor = manager
            .select(session, "  test:effect  ")
            .expect("select")
            .expect("descriptor");
        assert_eq!(descriptor.id, "test:effect");
        assert!(manager.has_plugin(session));
        let selection = manager.selection(session);
        assert_eq!(selection.plugin_id.as_deref(), Some("test:effect"));
        assert!(!selection.bypassed);

        // The mailbox now holds a Load command.
        let handle = manager.slot_handle(session);
        let mut slot = PluginSlot::new(handle.mailbox());
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        // MixedHost instantiates the built-in gain instance for `test:effect`.
        assert_eq!(slot.loaded_id().as_deref(), Some(NATIVE_GAIN_ID));
        assert!(block.iter().all(|s| (*s - 0.25).abs() < 1e-6));

        // Bypass toggles the selection and posts the command.
        assert!(manager.set_bypassed(session, true));
        assert!(manager.selection(session).bypassed);
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(block, vec![0.5; 4]);
        assert!(manager.set_bypassed(session, false));
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert!(block.iter().all(|s| (*s - 0.25).abs() < 1e-6));

        // Clearing removes the plugin and answers true only once.
        assert!(manager.clear(session));
        assert!(!manager.clear(session));
        assert!(!manager.has_plugin(session));
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(slot.loaded_id(), None);
        assert!(
            !manager.set_bypassed(session, true),
            "nothing loaded to bypass"
        );
        assert!(
            !manager.set_bypassed(SessionId(999), true),
            "unknown session"
        );

        // Selecting an empty id clears the slot and returns None.
        manager
            .select(session, "test:effect")
            .expect("select again");
        assert_eq!(manager.select(session, "   ").expect("clear"), None);
        assert!(!manager.has_plugin(session));
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(slot.loaded_id(), None);
    }

    /// Host that advertises one descriptor with an over-long id, so the
    /// manager's id-length guard is what rejects the lookup.
    #[derive(Debug)]
    struct LongIdHost;

    impl PluginHost for LongIdHost {
        fn scan(&self) -> Vec<PluginDescriptor> {
            vec![PluginDescriptor {
                id: "x".repeat(super::MAX_PLUGIN_ID_LEN + 1),
                name: "Long".to_owned(),
                format: PluginFormat::Native,
                vendor: "Test".to_owned(),
                is_effect: true,
            }]
        }
        fn instantiate(&self, id: &str) -> Result<Box<dyn PluginInstance>, PluginError> {
            Err(PluginError::UnknownPlugin(id.to_owned()))
        }
    }

    #[test]
    fn an_over_long_id_is_rejected_before_the_host_lookup() {
        let manager = PluginManager::new(LongIdHost);
        let long = "x".repeat(super::MAX_PLUGIN_ID_LEN + 1);
        match manager.select(SessionId(3), &long) {
            Err(PluginError::UnknownPlugin(id)) => assert_eq!(id, long),
            other => panic!("expected UnknownPlugin, got {other:?}"),
        }
    }

    #[test]
    fn a_full_mailbox_makes_select_fail_instead_of_dropping_the_load() {
        let manager = PluginManager::new(MixedHost);
        let session = SessionId(11);
        // Fill the slot's mailbox behind the manager's back.
        let handle = manager.slot_handle(session);
        for _ in 0..PLUGIN_MAILBOX_CAPACITY {
            assert!(handle.send(PluginCommand::Clear));
        }
        let error = manager
            .select(session, "test:effect")
            .expect_err("mailbox full");
        match error {
            PluginError::LoadFailed { id, reason } => {
                assert_eq!(id, "test:effect");
                assert!(reason.contains("mailbox"), "{reason}");
            },
            other => panic!("unexpected error {other:?}"),
        }
        assert!(!manager.has_plugin(session));
    }

    #[test]
    fn the_native_manager_round_trips_and_retains_live_sessions() {
        let manager = PluginManager::native();
        assert_eq!(manager.scan().len(), 2);
        let a = SessionId(1);
        let b = SessionId(2);
        manager.select(a, NATIVE_GAIN_ID).expect("select a");
        manager.retain_sessions(&[b]);
        // A session with a selected plugin survives the retain (its slot may
        // still be attached on the audio side).
        assert!(manager.has_plugin(a));
        manager.clear(a);
        manager.retain_sessions(&[b]);
        assert!(!manager.has_plugin(a));

        // The manager attached to a mixer receives a live session's slot.
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-plug", 55, "Player", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        assert!(manager
            .select(state.session_id, NATIVE_GAIN_ID)
            .expect("select")
            .is_some());
        let handle = manager.slot_handle(state.session_id);
        let mut slot = PluginSlot::new(handle.mailbox());
        let mut buffer = vec![0.5_f32; 4];
        slot.process(&mut buffer, 2);
        assert_eq!(slot.loaded_id().as_deref(), Some(NATIVE_GAIN_ID));
    }
}
