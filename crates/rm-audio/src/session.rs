//! COM audio session manager (`IMMDeviceEnumerator`, `IAudioSessionManager2`,
//! `IAudioSessionNotification`) — §0.5 thread #2.
//!
//! This module runs on the COM/MTA thread. It discovers sessions on the current
//! default render endpoint, tracks them by [`SessionId`], and emits
//! [`SessionEvent`] values to the UI thread through a bounded channel with
//! `try_send` (never blocking).
//!
//! `RegisterSessionNotification` is followed immediately by `GetSessionEnumerator`
//! so sessions that already exist when RustMixer starts are discovered (§0.5).
//!
//! `unsafe` is authorised in this file only for COM pointer unwrapping (§11.9);
//! every block carries a `// SAFETY:` comment.

use crate::error::AudioError;
use crate::types::{BusKind, ChannelState, SessionEvent, SessionGuid, SessionId};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::sync::Arc;

/// Capacity of the session-event channel (§3.1: `bounded(64)` + `try_send`).
pub const SESSION_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Sends a [`SessionEvent`] without ever blocking.
///
/// Returns `true` when the event was queued. A full or disconnected channel is
/// logged and the event is dropped, as required by §3.1.
pub fn try_send_event(events: &Sender<SessionEvent>, event: SessionEvent) -> bool {
    match events.try_send(event) {
        Ok(()) => true,
        Err(crossbeam_channel::TrySendError::Full(_)) => {
            tracing::warn!("session event channel full; dropping event");
            false
        },
        Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
            tracing::warn!("session event channel disconnected; dropping event");
            false
        },
    }
}

/// Snapshot of one audio session, as returned by the COM enumeration layer.
///
/// This is an OS-agnostic description: the Windows implementation fills it from
/// `IAudioSessionControl2` and `ISimpleAudioVolume`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDescriptor {
    /// Hot-path identifier (FNV-1a hash of the instance identifier).
    pub id: SessionId,
    /// Original `GetSessionInstanceIdentifier()` string.
    pub guid: SessionGuid,
    /// Owning process identifier.
    pub pid: u32,
    /// Process display name (exe stem, or the session display name when set).
    pub display_name: String,
    /// Full path to the process executable, when it could be resolved.
    pub exe_path: String,
}

impl SessionDescriptor {
    /// Builds a descriptor from the COM-provided strings.
    ///
    /// `exe_path` may be empty for system sounds; the display name falls back to
    /// the executable stem and finally to `"Unknown"`.
    #[must_use]
    pub fn from_com(
        instance_identifier: &str,
        pid: u32,
        session_display_name: &str,
        exe_path: &str,
    ) -> Self {
        let id = SessionId::from_guid_str(instance_identifier);
        let guid = SessionGuid(instance_identifier.to_owned());

        let display_name = if session_display_name.is_empty() {
            crate::process::display_name_from_path(exe_path)
        } else {
            session_display_name.to_owned()
        };

        Self {
            id,
            guid,
            pid,
            display_name,
            exe_path: exe_path.to_owned(),
        }
    }
}

/// Tracks the sessions seen by the COM/MTA thread and maps them to their
/// [`ChannelState`] so the audio thread can read the faders and the UI can
/// read the meters.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    /// Active sessions keyed by hot-path id.
    channels: Mutex<Vec<Arc<ChannelState>>>,
}

impl SessionRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            channels: Mutex::new(Vec::new()),
        }
    }

    /// Returns the number of tracked sessions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.channels.lock().len()
    }

    /// Returns `true` when no session is tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.channels.lock().is_empty()
    }

    /// Inserts a session, returning its shared state. If the session is already
    /// registered, the existing state is returned unchanged (duplicate
    /// notifications are ignored).
    pub fn insert(&self, descriptor: &SessionDescriptor, bus: BusKind) -> Arc<ChannelState> {
        let mut channels = self.channels.lock();
        if let Some(existing) = channels.iter().find(|c| c.session_id == descriptor.id) {
            return Arc::clone(existing);
        }
        let state = Arc::new(ChannelState::new(
            descriptor.id,
            descriptor.guid.clone(),
            descriptor.pid,
            descriptor.display_name.as_str(),
            descriptor.exe_path.as_str(),
            bus,
        ));
        channels.push(Arc::clone(&state));
        state
    }

    /// Removes a session by id, returning `true` when it existed.
    pub fn remove(&self, id: SessionId) -> bool {
        let mut channels = self.channels.lock();
        let before = channels.len();
        channels.retain(|c| c.session_id != id);
        channels.len() != before
    }

    /// Returns the state of a session.
    #[must_use]
    pub fn get(&self, id: SessionId) -> Option<Arc<ChannelState>> {
        self.channels
            .lock()
            .iter()
            .find(|c| c.session_id == id)
            .map(Arc::clone)
    }

    /// Returns a snapshot of all tracked channel states.
    #[must_use]
    pub fn snapshot(&self) -> Vec<Arc<ChannelState>> {
        self.channels.lock().clone()
    }
}

/// Builds the [`SessionEvent::Appeared`] event for a descriptor.
#[must_use]
pub fn appeared_event(descriptor: &SessionDescriptor) -> SessionEvent {
    SessionEvent::Appeared {
        id: descriptor.id,
        guid: descriptor.guid.clone(),
        pid: descriptor.pid,
        display_name: descriptor.display_name.clone(),
        exe_path: descriptor.exe_path.clone(),
    }
}

/// Builds every event that the appearance of `descriptor` must publish: the
/// [`SessionEvent::Appeared`] event, followed by
/// [`SessionEvent::ObsLoopWarning`] when the executable is OBS (§0.10).
///
/// The COM/MTA thread sends these in order so the UI can show the `! LOOP`
/// badge and keep OBS off the Stream Bus.
#[must_use]
pub fn appeared_events(descriptor: &SessionDescriptor) -> Vec<SessionEvent> {
    let mut events = vec![appeared_event(descriptor)];
    if is_obs_executable(&descriptor.exe_path) {
        events.push(SessionEvent::ObsLoopWarning { id: descriptor.id });
    }
    events
}

/// Returns `true` when the executable is OBS, which must be kept off the
/// Stream Bus to avoid a capture loop (§0.10). Matching is case-insensitive on
/// the file name `obs64.exe`.
#[must_use]
pub fn is_obs_executable(exe_path: &str) -> bool {
    crate::process::file_name_of(exe_path).eq_ignore_ascii_case("obs64.exe")
}

/// Builds the [`SessionEvent::DefaultDeviceChanged`] event for the
/// endpoint-notification callback.
///
/// The callback fires for every flow (render/capture) and role (console,
/// multimedia, communications). Only a **render** endpoint played to the
/// **console** role changes the device the mixer renders to, and an empty
/// device id (Windows can signal "no default device left") is reported as no
/// event so the UI never shows an empty device.
///
/// `is_render` / `is_console_role` are passed by the caller so the decision is
/// unit-testable without COM: the Windows callback maps
/// `flow == eRender` and `role == eConsole` onto them.
#[must_use]
pub fn default_device_changed_event(
    is_render: bool,
    is_console_role: bool,
    new_device_id: &str,
) -> Option<SessionEvent> {
    if !is_render || !is_console_role || new_device_id.is_empty() {
        return None;
    }
    Some(SessionEvent::DefaultDeviceChanged {
        new_device_id: new_device_id.to_owned(),
    })
}

// ==============================================================================
// SESSION THREAD (thread #2 of §0.5)
// ==============================================================================

/// How often the session thread wakes to check its stop flag, in milliseconds.
pub const SESSION_THREAD_TICK_MS: u64 = 100;

/// Number of session-thread ticks between full reconciliations (1 s).
pub const SESSION_RECONCILE_EVERY_TICKS: u32 = 10;

/// Handle to the COM/MTA session thread.
///
/// Dropping the handle asks the thread to stop and joins it, which drops the
/// [`ComSessionManager`] (and so calls `UnregisterSessionNotification`) on the
/// same thread that registered it.
pub struct SessionThread {
    /// Stop flag: 0 = run, 1 = stop. Written with `Release`, read with `Acquire`.
    stop: Arc<std::sync::atomic::AtomicU32>,
    /// Join handle of the session thread.
    handle: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for SessionThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionThread")
            .field(
                "running",
                &(self.stop.load(std::sync::atomic::Ordering::Acquire) == 0),
            )
            .finish()
    }
}

impl SessionThread {
    /// Spawns the COM/MTA session thread (thread #2 of §0.5).
    ///
    /// On Windows the thread initializes COM in the multithreaded apartment,
    /// creates a [`ComSessionManager`] on the default render endpoint and idles
    /// until dropped. On non-Windows hosts the thread does nothing, so the
    /// crate still builds for lint jobs.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] when the thread cannot be spawned.
    pub fn spawn(
        events: Sender<SessionEvent>,
        registry: Arc<SessionRegistry>,
    ) -> Result<Self, AudioError> {
        let stop = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let stop_for_thread = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("rm-audio-session".to_owned())
            .spawn(move || session_thread_main(events, registry, stop_for_thread))
            .map_err(|source| AudioError::Unexpected(format!("session thread spawn: {source}")))?;

        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Returns `true` while the session thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::Acquire) == 0
    }

    /// Signals the thread to stop and waits for it to finish.
    pub fn stop(mut self) {
        self.stop.store(1, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SessionThread {
    fn drop(&mut self) {
        self.stop.store(1, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Body of the COM/MTA session thread.
fn session_thread_main(
    events: Sender<SessionEvent>,
    registry: Arc<SessionRegistry>,
    stop: Arc<std::sync::atomic::AtomicU32>,
) {
    #[cfg(windows)]
    {
        use std::sync::atomic::Ordering;

        let apartment = match ComApartment::init_mta() {
            Ok(apartment) => apartment,
            Err(error) => {
                tracing::error!(%error, "COM/MTA initialization failed; session discovery disabled");
                return;
            },
        };

        let manager = match ComSessionManager::new(events.clone(), Arc::clone(&registry)) {
            Ok(manager) => Some(manager),
            Err(error) => {
                tracing::error!(%error, "session manager unavailable; session discovery disabled");
                None
            },
        };

        let mut ticks: u32 = 0;
        while stop.load(Ordering::Acquire) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(SESSION_THREAD_TICK_MS));
            ticks = ticks.wrapping_add(1);
            // Every 10 ticks (1 s) reconcile against the live session list so
            // sessions that ended without a notification are removed and the
            // UI receives `Disappeared`.
            if ticks.is_multiple_of(SESSION_RECONCILE_EVERY_TICKS) {
                if let Some(manager) = &manager {
                    manager.reconcile();
                }
            }
        }

        // Drop the manager before the apartment guard: unregistration must
        // happen while COM is still initialized on this thread.
        drop(manager);
        drop(apartment);
    }
    #[cfg(not(windows))]
    {
        let _ = (&events, &registry, &stop);
        tracing::debug!("session thread is a no-op on non-Windows hosts");
    }
}

// ==============================================================================
// WINDOWS COM IMPLEMENTATION
// ==============================================================================

#[cfg(windows)]
pub use windows_impl::{ComApartment, ComSessionManager, SessionNotificationSink};

#[cfg(windows)]
mod windows_impl {
    //! Thin wrappers over the `windows` crate's COM interfaces.
    //!
    //! Every method here must be called from the COM/MTA thread (thread #2 of
    //! §0.5). The module never touches Slint and never blocks in a callback.

    use super::{
        appeared_events, default_device_changed_event, is_obs_executable, try_send_event,
        SessionDescriptor, SessionRegistry,
    };
    use crate::error::AudioError;
    use crate::types::{BusKind, SessionEvent, SessionGuid, SessionId};
    use crossbeam_channel::Sender;
    use std::sync::Arc;
    use windows::core::{implement, Interface, Ref, Result as WinResult};
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, EDataFlow, ERole, IAudioSessionControl, IAudioSessionControl2,
        IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl,
        IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
        DEVICE_STATE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    /// `IAudioSessionNotification` implementation that forwards session-created
    /// notifications into [`SessionRegistry`] and the UI event channel.
    ///
    /// The COM callback runs on a Windows-owned thread; it never blocks, never
    /// calls WASAPI, and only uses `try_send` (O(1), non-blocking).
    #[implement(IAudioSessionNotification)]
    pub struct SessionNotificationSink {
        /// Sender to the UI thread.
        events: Sender<SessionEvent>,
        /// Process-global registry for session state.
        registry: Arc<SessionRegistry>,
    }

    impl SessionNotificationSink {
        /// Creates a sink that forwards to `events` and registers into `registry`.
        #[must_use]
        pub fn new(events: Sender<SessionEvent>, registry: Arc<SessionRegistry>) -> Self {
            Self { events, registry }
        }
    }

    impl IAudioSessionNotification_Impl for SessionNotificationSink_Impl {
        fn OnSessionCreated(&self, newsession: Ref<'_, IAudioSessionControl>) -> WinResult<()> {
            if let Some(control) = newsession.as_ref() {
                if let Some(descriptor) = describe_session(control) {
                    self.registry.insert(&descriptor, BusKind::Monitor);
                    for event in appeared_events(&descriptor) {
                        let _ = try_send_event(&self.events, event);
                    }
                }
            }
            // Never propagate an error into Windows: a failed notification must
            // not tear down the COM session manager.
            Ok(())
        }
    }

    /// `IMMNotificationClient` implementation that forwards default render
    /// endpoint changes into the UI event channel as
    /// [`SessionEvent::DefaultDeviceChanged`].
    ///
    /// The callback runs on a Windows-owned thread; it never blocks, never
    /// calls WASAPI and only uses `try_send`.
    #[implement(IMMNotificationClient)]
    pub struct DefaultDeviceSink {
        /// Sender to the UI thread.
        events: Sender<SessionEvent>,
    }

    impl DefaultDeviceSink {
        /// Creates a sink that forwards to `events`.
        #[must_use]
        pub fn new(events: Sender<SessionEvent>) -> Self {
            Self { events }
        }
    }

    impl IMMNotificationClient_Impl for DefaultDeviceSink_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &windows::core::PCWSTR,
            _dwnewstate: DEVICE_STATE,
        ) -> WinResult<()> {
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &windows::core::PCWSTR) -> WinResult<()> {
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &windows::core::PCWSTR) -> WinResult<()> {
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            pwstrdefaultdeviceid: &windows::core::PCWSTR,
        ) -> WinResult<()> {
            // SAFETY: (1) `pwstrdefaultdeviceid` is a NUL-terminated wide
            // string supplied by Windows for the duration of the callback;
            // `to_string` copies it before returning. (2) The compiler cannot
            // verify the pointer is valid or terminated; the COM contract for
            // `OnDefaultDeviceChanged` guarantees both (the pointer may be
            // null, which `PCWSTR::to_string` handles via an empty check).
            // (3) The pointer is not stored, so it cannot dangle afterwards.
            let device_id = if pwstrdefaultdeviceid.is_null() {
                String::new()
            } else {
                unsafe { pwstrdefaultdeviceid.to_string() }.unwrap_or_default()
            };
            if let Some(event) =
                default_device_changed_event(flow == eRender, role == eConsole, &device_id)
            {
                let _ = try_send_event(&self.events, event);
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &windows::core::PCWSTR,
            _key: &PROPERTYKEY,
        ) -> WinResult<()> {
            Ok(())
        }
    }

    /// RAII guard for `CoInitializeEx` on the current thread.
    ///
    /// Calls `CoUninitialize` on drop. Must only be used from the COM/MTA
    /// thread; the UI thread is STA and never creates this guard.
    pub struct ComApartment {
        /// Whether `CoInitializeEx` succeeded (and so `CoUninitialize` is needed).
        initialized: bool,
    }

    impl ComApartment {
        /// Initializes COM in the multithreaded apartment (MTA).
        ///
        /// Returns `Ok(guard)` on `S_OK` or `S_FALSE` (already initialized on
        /// this thread).
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::ComInit`] for any HRESULT other than `S_OK`
        /// and `S_FALSE`.
        pub fn init_mta() -> Result<Self, AudioError> {
            // SAFETY: `CoInitializeEx` is the documented COM entry point. The
            // second parameter selects the multithreaded apartment, which the
            // §0.5 thread model requires for the COM/MTA thread. No pointers
            // are passed, so there is nothing the compiler could not verify.
            let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if result.is_ok() {
                Ok(Self { initialized: true })
            } else {
                Err(AudioError::ComInit(result.0 as u32))
            }
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: balances the successful `CoInitializeEx` in
                // `init_mta` on the same thread. `initialized` is only true
                // when that call returned `S_OK`/`S_FALSE`, so the uninit count
                // matches and no other guard can double-free it.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// Discovers and tracks audio sessions on the default render endpoint.
    pub struct ComSessionManager {
        /// The session manager COM object for the current default endpoint.
        manager: IAudioSessionManager2,
        /// Sink handed to `RegisterSessionNotification` (kept alive for the
        /// lifetime of the registration).
        sink: IAudioSessionNotification,
        /// Endpoint enumerator kept alive for the device-change notification.
        enumerator: IMMDeviceEnumerator,
        /// Sink handed to `RegisterEndpointNotificationCallback` (kept alive
        /// for the lifetime of the registration).
        device_sink: IMMNotificationClient,
        /// Event channel to the UI thread.
        events: Sender<SessionEvent>,
        /// Process-global registry of session states.
        registry: Arc<SessionRegistry>,
    }

    impl ComSessionManager {
        /// Creates the manager on the default render endpoint and registers
        /// for session notifications.
        ///
        /// # Errors
        ///
        /// - [`AudioError::EnumeratorCreate`] when `IMMDeviceEnumerator` cannot
        ///   be created.
        /// - [`AudioError::DeviceNotFound`] when there is no default render device.
        /// - [`AudioError::SessionEnumeration`] when the session manager cannot
        ///   be activated or notification registration fails.
        pub fn new(
            events: Sender<SessionEvent>,
            registry: Arc<SessionRegistry>,
        ) -> Result<Self, AudioError> {
            // SAFETY: `CoCreateInstance` creates the COM object identified by
            // `MMDeviceEnumerator` (a class id, not an interface), no outer
            // object is passed (`None`), and `CLSCTX_ALL` is valid. The returned
            // interface follows the `out`-pointer ownership convention.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|e| AudioError::EnumeratorCreate(e.code().0 as u32))?;

            // SAFETY: the enumerator is a live COM object returned by the call
            // above. `GetDefaultAudioEndpoint` returns a counted reference that
            // we own; it is stored in a `Result` and dropped (released) on error.
            let device =
                unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| {
                    AudioError::DeviceNotFound {
                        device_id: format!(
                            "default console render device (HRESULT {:#010x})",
                            e.code().0
                        ),
                    }
                })?;

            // SAFETY: `device` is a live `IMMDevice`. `Activate` returns a
            // counted reference to the requested interface; the parameter list
            // matches the Win32 signature (`CLSCTX_ALL`, no activation params).
            let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|e| AudioError::SessionEnumeration(e.code().0 as u32))?;

            // Build the COM callback object, then obtain its interface pointer.
            // The `IAudioSessionNotification` reference keeps the implementor
            // alive for as long as the registration lasts.
            let callbacks = SessionNotificationSink::new(events.clone(), Arc::clone(&registry));
            let sink: IAudioSessionNotification = callbacks.into();

            // SAFETY: `manager` is a live `IAudioSessionManager2` and `sink` is a
            // live `IAudioSessionNotification` pointer owned by this struct. The
            // callback body neither blocks nor calls WASAPI.
            if let Err(error) = unsafe { manager.RegisterSessionNotification(&sink) } {
                return Err(AudioError::SessionEnumeration(error.code().0 as u32));
            }

            // Endpoint notifications (§3.1 `SessionEvent::DefaultDeviceChanged`):
            // register on the same enumerator so a default render device change
            // reaches the UI. A failure here is logged and session discovery
            // keeps working without device-change events (§4.5).
            let device_callbacks = DefaultDeviceSink::new(events.clone());
            let device_sink: IMMNotificationClient = device_callbacks.into();
            if let Err(error) =
                unsafe { enumerator.RegisterEndpointNotificationCallback(&device_sink) }
            {
                tracing::warn!(%error, "endpoint notification unavailable; device changes are not reported");
            }

            let this = Self {
                manager,
                sink,
                enumerator,
                device_sink,
                events,
                registry,
            };

            // §0.5: calling GetSessionEnumerator immediately after
            // RegisterSessionNotification surfaces the sessions that already
            // exist (they are not delivered as notifications).
            this.enumerate_existing()?;

            Ok(this)
        }

        /// Enumerates the sessions that exist right now and emits `Appeared`
        /// events for each newly seen session.
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::SessionEnumeration`] when the session
        /// enumerator cannot be obtained.
        pub fn enumerate_existing(&self) -> Result<(), AudioError> {
            // SAFETY: `self.manager` is a live COM object owned by this struct.
            let enumerator = unsafe { self.manager.GetSessionEnumerator() }
                .map_err(|e| AudioError::SessionEnumeration(e.code().0 as u32))?;

            // SAFETY: the enumerator is a live COM object returned above.
            let count = unsafe { enumerator.GetCount() }
                .map_err(|e| AudioError::SessionEnumeration(e.code().0 as u32))?;

            for index in 0..count {
                // SAFETY: `index` is within `0..count` as reported by `GetCount`.
                let control = match unsafe { enumerator.GetSession(index) }.ok() {
                    Some(control) => control,
                    None => continue,
                };
                self.observe(&control);
            }
            Ok(())
        }

        /// Registers a session control if it is new and emits `Appeared` only
        /// for sessions the registry had not seen before.
        fn observe(&self, control: &IAudioSessionControl) {
            if let Some(descriptor) = describe_session(control) {
                let already_known = self.registry.get(descriptor.id).is_some();
                if !already_known {
                    self.registry.insert(&descriptor, BusKind::Monitor);
                    for event in appeared_events(&descriptor) {
                        let _ = try_send_event(&self.events, event);
                    }
                }
            }
        }

        /// Reconciles the registry with the sessions that exist right now.
        ///
        /// Adds sessions that appeared without a notification (e.g. during a
        /// device change) and removes sessions that no longer exist, emitting
        /// [`SessionEvent::Appeared`] / [`SessionEvent::Disappeared`] for each
        /// change. Safe to call periodically from the COM/MTA thread.
        pub fn reconcile(&self) {
            let Ok(enumerator) = (unsafe { self.manager.GetSessionEnumerator() }) else {
                return;
            };
            let Ok(count) = (unsafe { enumerator.GetCount() }) else {
                return;
            };

            let mut live: Vec<SessionDescriptor> = Vec::new();
            for index in 0..count {
                // SAFETY: `index` is within `0..count` as reported by `GetCount`.
                if let Ok(control) = unsafe { enumerator.GetSession(index) } {
                    if let Some(descriptor) = describe_session(&control) {
                        if !live.iter().any(|d| d.id == descriptor.id) {
                            live.push(descriptor);
                        }
                    }
                }
            }

            // New sessions first (appear).
            for descriptor in &live {
                if self.registry.get(descriptor.id).is_none() {
                    self.registry.insert(descriptor, BusKind::Monitor);
                    for event in appeared_events(descriptor) {
                        let _ = try_send_event(&self.events, event);
                    }
                }
            }

            // Then remove sessions that vanished since the last reconcile.
            let vanished: Vec<SessionId> = self
                .registry
                .snapshot()
                .iter()
                .map(|channel| channel.session_id)
                .filter(|id| !live.iter().any(|descriptor| descriptor.id == *id))
                .collect();
            for id in vanished {
                if self.registry.remove(id) {
                    let _ = try_send_event(&self.events, SessionEvent::Disappeared { id });
                }
            }
        }

        /// Returns the session GUID string associated with a descriptor.
        #[must_use]
        pub fn guid_of(descriptor: &SessionDescriptor) -> SessionGuid {
            descriptor.guid.clone()
        }

        /// Returns `true` when the session belongs to OBS and must not be
        /// routed to the Stream Bus (§0.10).
        #[must_use]
        pub fn is_obs_session(descriptor: &SessionDescriptor) -> bool {
            is_obs_executable(&descriptor.exe_path)
        }
    }

    /// Removes the session notification registration when the manager goes away.
    ///
    /// `UnregisterSessionNotification` must never run inside a callback; this
    /// `Drop` runs on the COM/MTA owner thread after the callback objects have
    /// been released.
    impl Drop for ComSessionManager {
        fn drop(&mut self) {
            // SAFETY: `self.manager` is live and `self.sink` is the exact
            // interface registered in `new`. Registration and unregistration
            // both happen on the COM/MTA owner thread, never inside a callback.
            let _ = unsafe { self.manager.UnregisterSessionNotification(&self.sink) };
            // SAFETY: `self.enumerator` is live (the same object registered in
            // `new`) and `self.device_sink` is the exact interface passed to
            // `RegisterEndpointNotificationCallback`. Both calls happen on the
            // COM/MTA owner thread after all callbacks have returned.
            let _ = unsafe {
                self.enumerator
                    .UnregisterEndpointNotificationCallback(&self.device_sink)
            };
        }
    }

    /// Resolves the descriptor of a COM session control.
    ///
    /// Returns `None` for sessions that do not expose an instance identifier
    /// (which cannot be tracked) and for the system-sounds session, which is
    /// not a user-mixable application.
    fn describe_session(control: &IAudioSessionControl) -> Option<SessionDescriptor> {
        // SAFETY: `control` is a live COM object supplied by Windows. The cast
        // to `IAudioSessionControl2` runs `QueryInterface`; failure means the
        // session is an older one without the extended interface.
        let control2: IAudioSessionControl2 = control.cast().ok()?;

        // SAFETY: `control2` is live. `IsSystemSoundsSession` returns
        // `S_OK` (0) when the session belongs to system sounds; `S_FALSE`
        // otherwise. A failing HRESULT is treated as "not system sounds".
        let is_system_sounds = unsafe { control2.IsSystemSoundsSession() }.is_ok();
        if is_system_sounds {
            return None;
        }

        // SAFETY: `control2` is a live COM object; the returned `PWSTR` is
        // owned by us and freed by the `PWSTR` drop glue.
        let instance_identifier = unsafe { control2.GetSessionInstanceIdentifier() }
            .ok()
            .and_then(|pwstr| unsafe { pwstr.to_string() }.ok())
            .unwrap_or_default();
        if instance_identifier.is_empty() {
            return None;
        }

        // SAFETY: `control` is a live COM interface; `GetDisplayName` returns
        // an owned `PWSTR` that is copied into a `String` and freed here.
        let session_display_name = unsafe { control.GetDisplayName() }
            .ok()
            .and_then(|pwstr| unsafe { pwstr.to_string() }.ok())
            .unwrap_or_default();

        // SAFETY: `GetProcessId` has no pointer parameters.
        let pid = unsafe { control2.GetProcessId() }.unwrap_or(0);

        let exe_path = if pid != 0 {
            crate::process::executable_path_for_pid(pid)
        } else {
            String::new()
        };

        Some(SessionDescriptor::from_com(
            &instance_identifier,
            pid,
            &session_display_name,
            &exe_path,
        ))
    }

    /// Extracts the id of a descriptor for diagnostics.
    ///
    /// §6.2 exception: the callers are the diagnostics tests, which
    /// `cargo clippy` does not analyse, so the function looks unused.
    #[allow(dead_code)]
    #[must_use]
    pub fn session_id_of(descriptor: &SessionDescriptor) -> SessionId {
        descriptor.id
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        appeared_event, appeared_events, default_device_changed_event, is_obs_executable,
        try_send_event, SessionDescriptor, SessionRegistry, SESSION_EVENT_CHANNEL_CAPACITY,
    };
    use crate::types::{BusKind, SessionEvent, SessionId};
    use crossbeam_channel::bounded;

    #[test]
    fn descriptor_derives_name_from_executable_stem() {
        let descriptor = SessionDescriptor::from_com(
            "spotify.exe|1234|{abc}",
            4242,
            "",
            r"C:\Program Files\Spotify\Spotify.exe",
        );
        assert_eq!(descriptor.display_name, "Spotify");
        assert_eq!(descriptor.pid, 4242);
        assert_eq!(descriptor.guid.0, "spotify.exe|1234|{abc}");
        assert_eq!(
            descriptor.id,
            SessionId::from_guid_str("spotify.exe|1234|{abc}")
        );
    }

    #[test]
    fn descriptor_prefers_the_session_display_name() {
        let descriptor = SessionDescriptor::from_com("{g}", 1, "My App", r"C:\x\y.exe");
        assert_eq!(descriptor.display_name, "My App");
    }

    #[test]
    fn descriptor_falls_back_to_unknown_without_names() {
        let descriptor = SessionDescriptor::from_com("{g}", 1, "", "");
        assert_eq!(descriptor.display_name, "Unknown");
    }

    #[test]
    fn registry_deduplicates_and_removes_sessions() {
        let registry = SessionRegistry::new();
        assert!(registry.is_empty());

        let descriptor = SessionDescriptor::from_com("{g}", 7, "App", r"C:\App.exe");
        let first = registry.insert(&descriptor, BusKind::Monitor);
        let second = registry.insert(&descriptor, BusKind::Monitor);
        assert_eq!(registry.len(), 1);
        assert!(std::sync::Arc::ptr_eq(&first, &second));

        assert!(registry.get(descriptor.id).is_some());
        assert!(registry.remove(descriptor.id));
        assert!(!registry.remove(descriptor.id));
        assert!(registry.is_empty());
    }

    #[test]
    fn try_send_event_never_blocks_and_drops_when_full() {
        let (tx, rx) = bounded(1);
        let event = SessionEvent::CrashRecovered;
        assert!(try_send_event(&tx, event.clone()));
        // Channel is full (capacity 1): the second send must return false, not block.
        assert!(!try_send_event(&tx, event));
        assert!(rx.try_recv().is_ok());

        drop(rx);
        assert!(!try_send_event(&tx, SessionEvent::CrashRecovered));
    }

    #[test]
    fn channel_capacity_matches_the_specification() {
        assert_eq!(SESSION_EVENT_CHANNEL_CAPACITY, 64);
    }

    #[test]
    fn session_thread_spawns_and_stops() {
        let (tx, _rx) = bounded(4);
        let registry = std::sync::Arc::new(SessionRegistry::new());
        let thread = super::SessionThread::spawn(tx, registry).expect("spawn session thread");
        assert!(thread.is_running());
        thread.stop();
    }

    #[test]
    fn session_thread_stops_on_drop() {
        let (tx, _rx) = bounded(4);
        let registry = std::sync::Arc::new(SessionRegistry::new());
        let thread = super::SessionThread::spawn(tx, registry).expect("spawn session thread");
        drop(thread);
    }

    #[test]
    fn appeared_event_carries_the_descriptor_fields() {
        let descriptor = SessionDescriptor::from_com("{g}", 9, "Discord", r"C:\Discord.exe");
        match appeared_event(&descriptor) {
            SessionEvent::Appeared {
                id,
                guid,
                pid,
                display_name,
                exe_path,
            } => {
                assert_eq!(id, descriptor.id);
                assert_eq!(guid, descriptor.guid);
                assert_eq!(pid, 9);
                assert_eq!(display_name, "Discord");
                assert_eq!(exe_path, r"C:\Discord.exe");
            },
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn default_device_changed_event_filters_flow_role_and_empty_ids() {
        // A render/console default change produces the event with the new id.
        let event = default_device_changed_event(true, true, "{0.0.0.00000000}.{spk}")
            .expect("render console change emits an event");
        assert!(matches!(
            event,
            SessionEvent::DefaultDeviceChanged { ref new_device_id }
                if new_device_id == "{0.0.0.00000000}.{spk}"
        ));
        // Capture endpoints and non-console roles are ignored.
        assert!(default_device_changed_event(false, true, "{cap}").is_none());
        assert!(default_device_changed_event(true, false, "{mm}").is_none());
        assert!(default_device_changed_event(false, false, "{x}").is_none());
        // An empty device id (no default render endpoint left) is ignored.
        assert!(default_device_changed_event(true, true, "").is_none());
    }

    #[test]
    fn appeared_events_publishes_an_obs_loop_warning_for_obs() {
        let obs = SessionDescriptor::from_com(
            "{obs}",
            7,
            "OBS Studio",
            r"C:\Program Files\obs-studio\bin\64bit\obs64.exe",
        );
        let events = appeared_events(&obs);
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], SessionEvent::Appeared { id, .. } if id == obs.id));
        assert!(matches!(events[1], SessionEvent::ObsLoopWarning { id } if id == obs.id));

        let discord = SessionDescriptor::from_com("{d}", 8, "Discord", r"C:\Discord.exe");
        let plain = appeared_events(&discord);
        assert_eq!(plain.len(), 1);
        assert!(matches!(plain[0], SessionEvent::Appeared { .. }));
    }

    #[test]
    fn obs_detection_is_case_insensitive_on_file_name() {
        assert!(is_obs_executable(
            r"C:\Program Files\obs-studio\bin\64bit\obs64.exe"
        ));
        assert!(is_obs_executable(r"C:\X\OBS64.EXE"));
        assert!(!is_obs_executable(r"C:\X\obs32.exe"));
        assert!(!is_obs_executable(""));
    }
}
