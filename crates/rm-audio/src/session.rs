//! COM audio session manager (`IMMDeviceEnumerator`, `IAudioSessionManager2`,
//! `IAudioSessionNotification`) — §0.5 thread #2.
//!
//! Placeholder for the first commit. Every COM call in this module runs on the
//! COM/MTA thread; `RegisterSessionNotification` followed immediately by
//! `GetCount()` so already-existing sessions are discovered.
//!
//! // TODO (rm-audio): implement the COM session manager (IMMDeviceEnumerator, IAudioSessionManager2) in Step 5.
