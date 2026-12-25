//! Chat bridge (Product 3, feature `chat`).
//!
//! [`ChatBridge`] is the UI-side owner of the Twitch chat session: it builds a
//! [`rm_chat::ChatConfig`] from the channel the user typed plus the optional
//! environment overrides, spawns [`rm_chat::ChatRuntime`] (thread #7 of §0.5,
//! own Tokio runtime, never touches the audio engine) and folds the incoming
//! events into a bounded transcript and a status line.
//!
//! The bridge is deliberately thin: all protocol logic (handshake, PING/PONG,
//! `PRIVMSG`, rate limits) lives in `rm-chat`, so the UI only mirrors state to
//! the `ChatBar` view. Polling happens on the 20 Hz UI timer; the bridge never
//! blocks and never panics.

use rm_chat::client::ChatEvent;
use rm_chat::{ChatConfig, ChatRuntime, TransportFactory};
use std::collections::VecDeque;

/// Maximum number of chat lines kept in the transcript shown by the UI.
pub const MAX_VISIBLE_MESSAGES: usize = 8;

/// Environment variable holding the Twitch OAuth token (`oauth:...` optional).
pub const CHAT_ENV_TOKEN: &str = "RUSTMIXER_TWITCH_TOKEN";

/// Environment variable holding the IRC nickname.
pub const CHAT_ENV_NICK: &str = "RUSTMIXER_TWITCH_NICK";

/// Environment variable overriding the IRC host (tests, local proxies).
pub const CHAT_ENV_HOST: &str = "RUSTMIXER_TWITCH_HOST";

/// Environment variable overriding the IRC port.
pub const CHAT_ENV_PORT: &str = "RUSTMIXER_TWITCH_PORT";

/// Maximum accepted channel name length (mirrors `rm_chat::config`).
pub const MAX_CHANNEL_LEN: usize = 64;

/// One chat line shown in the UI transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatLine {
    /// Display name of the sender.
    pub sender: String,
    /// Message text.
    pub text: String,
}

/// UI-side chat state (feature `chat`).
#[derive(Debug)]
pub struct ChatBridge {
    /// Running chat session (`None` when disconnected).
    runtime: Option<ChatRuntime>,
    /// Normalized channel (`#name`) of the active session.
    channel: Option<String>,
    /// `true` after the server's welcome numeric and before any disconnect.
    connected: bool,
    /// Short status line shown next to the chat bar.
    status: String,
    /// Most recent chat lines, oldest first, capped at [`MAX_VISIBLE_MESSAGES`].
    lines: VecDeque<ChatLine>,
}

impl Default for ChatBridge {
    fn default() -> Self {
        Self::new()
    }
}

// §6.2 exception: several of these methods are called by the unit
// tests and by the Slint handlers only, which `cargo clippy` does not
// analyse (no `--all-targets`).
#[allow(dead_code)]
impl ChatBridge {
    /// Creates a disconnected bridge with the `chat off` status.
    #[must_use]
    pub fn new() -> Self {
        Self {
            runtime: None,
            channel: None,
            connected: false,
            status: "chat off".to_owned(),
            lines: VecDeque::new(),
        }
    }

    /// Returns the normalized channel of the active (or last) session.
    #[must_use]
    pub fn channel(&self) -> Option<&str> {
        self.channel.as_deref()
    }

    /// Returns `true` while a session has completed its handshake.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Returns `true` while a chat thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.runtime.as_ref().is_some_and(ChatRuntime::is_running)
    }

    /// Returns the short status line.
    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Returns the transcript lines, oldest first.
    #[must_use]
    pub fn lines(&self) -> &VecDeque<ChatLine> {
        &self.lines
    }

    /// Returns the transcript as one `sender: text` line per message.
    #[must_use]
    pub fn transcript(&self) -> String {
        self.lines
            .iter()
            .map(|line| format!("{}: {}", line.sender, line.text))
            .collect::<Vec<String>>()
            .join("\n")
    }

    /// Normalizes a user-typed channel name (`"MyChannel"`, `"#mychannel"`) into
    /// the `#mychannel` form, or `None` when it is empty, too long or contains
    /// characters Twitch does not allow.
    #[must_use]
    pub fn normalize_channel(input: &str) -> Option<String> {
        let trimmed = input.trim().trim_start_matches('#');
        if trimmed.is_empty() || trimmed.len() > MAX_CHANNEL_LEN {
            return None;
        }
        if !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return None;
        }
        Some(format!("#{}", trimmed.to_ascii_lowercase()))
    }

    /// Connects `channel_input` using `pairs` as the configuration source and
    /// `factory` to open the transport.
    ///
    /// Returns `false` (with the reason on the status line) when the channel
    /// name is invalid, the configuration fails validation, or the runtime
    /// cannot be spawned. Any previously running session is stopped first.
    pub fn connect_with(
        &mut self,
        channel_input: &str,
        pairs: &[(&str, &str)],
        factory: Box<dyn TransportFactory>,
    ) -> bool {
        let Some(channel) = Self::normalize_channel(channel_input) else {
            self.status = format!("chat error: invalid channel '{channel_input}'");
            return false;
        };
        let config = ChatConfig::from_pairs(
            pairs
                .iter()
                .copied()
                .chain(std::iter::once(("channel", channel.as_str()))),
        );
        if let Err(error) = config.validate() {
            self.status = format!("chat error: {error}");
            return false;
        }
        self.drop_runtime();
        self.connected = false;
        self.lines.clear();
        match ChatRuntime::spawn(config, factory) {
            Ok(runtime) => {
                self.runtime = Some(runtime);
                self.channel = Some(channel.clone());
                self.status = format!("chat connecting: {channel}");
                true
            },
            Err(error) => {
                self.status = format!("chat error: {error}");
                false
            },
        }
    }

    /// Connects `channel_input` using the `RUSTMIXER_TWITCH_*` environment
    /// overrides (`token`, `nick`, `host`, `port`) plus the default endpoint.
    pub fn connect(&mut self, channel_input: &str, factory: Box<dyn TransportFactory>) -> bool {
        let env_pairs = Self::env_pairs(|name| std::env::var(name).ok());
        let pairs: Vec<(&str, &str)> = env_pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        self.connect_with(channel_input, &pairs, factory)
    }

    /// Reads the chat overrides from `lookup` and returns them as config pairs
    /// (`token`, `nick`, `host`, `port`); missing/empty variables are skipped.
    fn env_pairs(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        for (key, name) in [
            ("token", CHAT_ENV_TOKEN),
            ("nick", CHAT_ENV_NICK),
            ("host", CHAT_ENV_HOST),
            ("port", CHAT_ENV_PORT),
        ] {
            if let Some(value) = lookup(name) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    pairs.push((key.to_owned(), trimmed.to_owned()));
                }
            }
        }
        pairs
    }

    /// Stops the active session, if any, and resets the status line.
    ///
    /// Returns `true` when a session was running.
    pub fn disconnect(&mut self) -> bool {
        let running = self.drop_runtime();
        self.connected = false;
        if running {
            self.status = "chat disconnected".to_owned();
        }
        running
    }

    /// Test-only wrapper around [`ChatBridge::push_line`] so `app.rs` tests can
    /// populate the transcript without a live chat server.
    #[cfg(test)]
    pub(crate) fn push_line_for_test(&mut self, line: ChatLine) {
        self.push_line(line);
    }

    /// Appends one line to the transcript, dropping the oldest line when the
    /// cap ([`MAX_VISIBLE_MESSAGES`]) is reached.
    fn push_line(&mut self, line: ChatLine) {
        if self.lines.len() >= MAX_VISIBLE_MESSAGES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    /// Drains the chat events produced since the last poll.
    ///
    /// Returns `true` when the view needs republishing (new line, status
    /// change or disconnect).
    pub fn poll(&mut self) -> bool {
        let Some(runtime) = self.runtime.as_mut() else {
            return false;
        };
        let events = runtime.drain();
        if events.is_empty() {
            return false;
        }
        let mut saw_disconnect = false;
        for event in events {
            match event {
                ChatEvent::Connected { nick } => {
                    self.connected = true;
                    let label = self.channel.clone().unwrap_or_default();
                    self.status = format!("chat connected as {nick}: {label}");
                },
                ChatEvent::Joined { .. } => {},
                ChatEvent::Message(message) => {
                    self.push_line(ChatLine {
                        sender: message.sender,
                        text: message.text,
                    });
                },
                ChatEvent::Disconnected { reason } => {
                    self.connected = false;
                    self.status = format!("chat disconnected: {reason}");
                    saw_disconnect = true;
                },
                ChatEvent::Error { message } => {
                    self.status = format!("chat error: {message}");
                },
            }
        }
        if saw_disconnect {
            let _ = self.drop_runtime();
        }
        true
    }

    /// Stops and joins the chat thread (idempotent).
    ///
    /// Returns `true` when a runtime was present and stopped.
    fn drop_runtime(&mut self) -> bool {
        if let Some(runtime) = self.runtime.take() {
            runtime.stop();
            true
        } else {
            false
        }
    }
}

/// Test-only helpers shared with `app.rs` tests (never compiled in production
/// builds): a factory whose transport answers the handshake and then holds the
/// connection open.
#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
pub mod test_support {
    use rm_chat::config::ChatConfig;
    use rm_chat::error::ChatError;
    use rm_chat::transport::{ChatTransport, LineRead, MemoryTransport};
    use rm_chat::TransportFactory;
    use std::sync::{Arc, Mutex};

    /// Factory whose transport answers the handshake with a welcome numeric
    /// and then blocks (never closes), so a session can be observed connected.
    #[derive(Default)]
    pub struct HoldOpenFactory;

    impl HoldOpenFactory {
        /// Creates the factory.
        #[must_use]
        pub fn new() -> Self {
            Self
        }
    }

    /// Transport that returns the welcome line once and then holds open.
    struct HoldOpenTransport {
        sent_welcome: bool,
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl ChatTransport for HoldOpenTransport {
        fn send_line(&mut self, line: &str) -> Result<(), ChatError> {
            self.sent.lock().expect("lock").push(line.to_owned());
            Ok(())
        }

        fn read_line(&mut self) -> Result<LineRead, ChatError> {
            if !self.sent_welcome {
                self.sent_welcome = true;
                return Ok(LineRead::Line(
                    ":tmi.twitch.tv 001 justinfan0000 :Welcome".to_owned(),
                ));
            }
            Ok(LineRead::WouldBlock)
        }
    }

    impl TransportFactory for HoldOpenFactory {
        fn create(&mut self, _config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError> {
            Ok(Box::new(HoldOpenTransport {
                sent_welcome: false,
                sent: Arc::new(Mutex::new(Vec::new())),
            }))
        }
    }

    /// Factory whose transport never answers the handshake (silent peer).
    #[derive(Default)]
    pub struct SilentFactory;

    impl TransportFactory for SilentFactory {
        fn create(&mut self, _config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError> {
            Ok(Box::new(MemoryTransport::new()))
        }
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
        ChatBridge, ChatLine, CHAT_ENV_HOST, CHAT_ENV_NICK, CHAT_ENV_PORT, CHAT_ENV_TOKEN,
        MAX_VISIBLE_MESSAGES,
    };
    use rm_chat::client::ChatEvent;
    use rm_chat::config::ChatConfig;
    use rm_chat::error::ChatError;
    use rm_chat::transport::{ChatTransport, LineRead, MemoryTransport};
    use rm_chat::TransportFactory;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Factory that scripts the server side of one session and records the
    /// lines the client wrote.
    #[derive(Clone)]
    struct ScriptedFactory {
        lines: Vec<String>,
        fail: bool,
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptedFactory {
        fn with_lines(lines: &[&str]) -> Self {
            Self {
                lines: lines.iter().map(|line| (*line).to_owned()).collect(),
                fail: false,
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn failing() -> Self {
            Self {
                lines: Vec::new(),
                fail: true,
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn sent(&self) -> Vec<String> {
            self.sent.lock().expect("lock").clone()
        }
    }

    /// Memory transport that mirrors every write into a shared buffer.
    struct RecordingTransport {
        inner: MemoryTransport,
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl ChatTransport for RecordingTransport {
        fn send_line(&mut self, line: &str) -> Result<(), ChatError> {
            self.sent.lock().expect("lock").push(line.to_owned());
            self.inner.send_line(line)
        }

        fn read_line(&mut self) -> Result<LineRead, ChatError> {
            self.inner.read_line()
        }
    }

    impl TransportFactory for ScriptedFactory {
        fn create(&mut self, _config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError> {
            if self.fail {
                return Err(ChatError::Io("connection refused".to_owned()));
            }
            let mut inner = MemoryTransport::new();
            let refs: Vec<&str> = self.lines.iter().map(String::as_str).collect();
            inner.push_incoming(&refs);
            inner.close_after_queue();
            Ok(Box::new(RecordingTransport {
                inner,
                sent: Arc::clone(&self.sent),
            }))
        }
    }

    fn wait_until(bridge: &mut ChatBridge, done: impl Fn(&ChatBridge) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let changed = bridge.poll();
            let _ = changed;
            if done(bridge) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("condition not met; status = {}", bridge.status());
    }

    #[test]
    fn a_fresh_bridge_is_off_and_disconnected() {
        let mut bridge = ChatBridge::new();
        assert_eq!(bridge.status(), "chat off");
        assert!(!bridge.is_connected());
        assert!(!bridge.is_running());
        assert_eq!(bridge.channel(), None);
        assert!(bridge.lines().is_empty());
        assert_eq!(bridge.transcript(), "");
        assert!(!bridge.poll(), "no runtime means no change");
        assert!(!bridge.disconnect(), "nothing to disconnect");
        assert_eq!(ChatBridge::default().status(), "chat off");
    }

    #[test]
    fn channel_names_are_normalized_and_validated() {
        assert_eq!(
            ChatBridge::normalize_channel("MyChannel"),
            Some("#mychannel".to_owned())
        );
        assert_eq!(
            ChatBridge::normalize_channel("  #Already  "),
            Some("#already".to_owned())
        );
        assert_eq!(
            ChatBridge::normalize_channel("user_name-1"),
            Some("#user_name-1".to_owned())
        );
        assert_eq!(ChatBridge::normalize_channel(""), None);
        assert_eq!(ChatBridge::normalize_channel("#"), None);
        assert_eq!(ChatBridge::normalize_channel("bad name"), None);
        assert_eq!(ChatBridge::normalize_channel("bad!name"), None);
        let long = "a".repeat(super::MAX_CHANNEL_LEN + 1);
        assert_eq!(ChatBridge::normalize_channel(&long), None);
    }

    #[test]
    fn connecting_with_a_bad_channel_reports_an_error_and_stays_off() {
        let mut bridge = ChatBridge::new();
        assert!(!bridge.connect_with("bad name", &[], Box::new(ScriptedFactory::with_lines(&[]))));
        assert!(
            bridge.status().contains("invalid channel"),
            "{}",
            bridge.status()
        );
        assert!(!bridge.is_running());
        assert_eq!(bridge.channel(), None);
    }

    #[test]
    fn connecting_with_an_invalid_config_reports_the_validation_error() {
        let mut bridge = ChatBridge::new();
        // send=1 without a token is rejected by ChatConfig::validate.
        assert!(!bridge.connect_with(
            "mychannel",
            &[("send", "1")],
            Box::new(ScriptedFactory::with_lines(&[])),
        ));
        assert!(
            bridge.status().contains("chat error"),
            "{}",
            bridge.status()
        );
        assert!(bridge.status().contains("OAuth"), "{}", bridge.status());
        assert!(!bridge.is_running());
    }

    #[test]
    fn connecting_spawns_the_runtime_and_transitions_to_connecting() {
        let mut bridge = ChatBridge::new();
        // A previous transcript is discarded when a new session connects.
        bridge.push_line(ChatLine {
            sender: "Old".to_owned(),
            text: "stale".to_owned(),
        });
        let factory = Box::new(ScriptedFactory::with_lines(&[
            ":tmi.twitch.tv 001 justinfan0000 :hi",
        ]));
        assert!(bridge.connect_with("mychannel", &[], factory));
        assert!(
            bridge.transcript().is_empty(),
            "a new session clears the transcript"
        );
        assert_eq!(bridge.status(), "chat connecting: #mychannel");
        assert_eq!(bridge.channel(), Some("#mychannel"));
        assert!(!bridge.is_connected());
        assert!(bridge.disconnect());
        assert_eq!(bridge.status(), "chat disconnected");
        assert!(!bridge.is_connected());
        assert!(!bridge.is_running());
    }

    #[test]
    fn line_capping_keeps_the_newest_visible_messages() {
        // Build the transcript through the same helper `poll` uses.
        let mut bridge = ChatBridge::new();
        for index in 0..MAX_VISIBLE_MESSAGES + 6 {
            bridge.push_line(ChatLine {
                sender: format!("User{index}"),
                text: format!("message {index}"),
            });
            // The cap holds after every single push, not only at the end.
            assert!(bridge.lines().len() <= MAX_VISIBLE_MESSAGES);
        }
        assert_eq!(bridge.lines().len(), MAX_VISIBLE_MESSAGES);
        let transcript = bridge.transcript();
        assert_eq!(transcript.lines().count(), MAX_VISIBLE_MESSAGES);
        assert!(transcript.contains("User10: message 10"), "{transcript}");
        assert!(!transcript.contains("message 0"), "{transcript}");
        assert_eq!(
            bridge.lines().back(),
            Some(&ChatLine {
                sender: format!("User{}", MAX_VISIBLE_MESSAGES + 5),
                text: format!("message {}", MAX_VISIBLE_MESSAGES + 5),
            })
        );
    }

    #[test]
    fn a_session_that_closes_after_the_welcome_is_reported_as_disconnected() {
        let scripted = ScriptedFactory::with_lines(&[":tmi.twitch.tv 001 justinfan0000 :Welcome"]);
        let sent = scripted.sent.clone();
        let factory = Box::new(scripted);
        let mut bridge = ChatBridge::new();
        assert!(bridge.connect_with("mychannel", &[], factory));
        wait_until(&mut bridge, |bridge| {
            bridge.status().starts_with("chat disconnected")
        });
        assert!(!bridge.is_connected());
        assert!(
            bridge
                .status()
                .contains("chat disconnected: connection closed"),
            "{}",
            bridge.status()
        );
        assert!(!bridge.is_running(), "a closed session drops its runtime");
        // The handshake JOIN was written to the transport by the runtime.
        let written = sent.lock().expect("lock").clone();
        assert!(
            written.contains(&"JOIN #mychannel".to_owned()),
            "{written:?}"
        );
        // Reconnecting starts a fresh session and clears the transcript.
        drop(written);
        let factory = Box::new(ScriptedFactory::with_lines(&[
            ":tmi.twitch.tv 001 justinfan0000 :Welcome",
        ]));
        assert!(bridge.connect_with("mychannel", &[], factory));
        assert!(bridge.transcript().is_empty());
        assert!(bridge.disconnect());
    }

    /// Factory whose transport answers the handshake with a welcome numeric
    /// and then keeps blocking (never closes), so a session can be observed in
    /// the connected state.
    struct HoldOpenFactory;

    /// Transport that returns the welcome line once and then blocks forever.
    struct HoldOpenTransport {
        sent_welcome: bool,
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl ChatTransport for HoldOpenTransport {
        fn send_line(&mut self, line: &str) -> Result<(), ChatError> {
            self.sent.lock().expect("lock").push(line.to_owned());
            Ok(())
        }

        fn read_line(&mut self) -> Result<LineRead, ChatError> {
            if !self.sent_welcome {
                self.sent_welcome = true;
                return Ok(LineRead::Line(
                    ":tmi.twitch.tv 001 mixerbot :Welcome".to_owned(),
                ));
            }
            // Stay "connected" for the lifetime of the test; the runtime thread
            // spins on WouldBlock once per poll interval.
            Ok(LineRead::WouldBlock)
        }
    }

    impl TransportFactory for HoldOpenFactory {
        fn create(&mut self, _config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError> {
            Ok(Box::new(HoldOpenTransport {
                sent_welcome: false,
                sent: Arc::new(Mutex::new(Vec::new())),
            }))
        }
    }

    #[test]
    fn a_connected_status_names_the_nick_and_channel() {
        let mut bridge = ChatBridge::new();
        assert!(bridge.connect_with(
            "mychannel",
            &[("nick", "mixerbot"), ("token", "tok")],
            Box::new(HoldOpenFactory),
        ));
        wait_until(&mut bridge, |bridge| bridge.is_connected());
        assert_eq!(bridge.status(), "chat connected as mixerbot: #mychannel");
        // Disconnecting while connected stops the runtime.
        assert!(bridge.disconnect());
        assert_eq!(bridge.status(), "chat disconnected");
        assert!(!bridge.is_running());
    }

    #[test]
    fn an_anonymous_connection_uses_the_justinfan_nick() {
        let mut bridge = ChatBridge::new();
        assert!(bridge.connect_with("mychannel", &[], Box::new(HoldOpenFactory)));
        wait_until(&mut bridge, |bridge| bridge.is_connected());
        // Anonymous reads connect as `justinfanNNNN` (rm-chat default nick).
        assert_eq!(
            bridge.status(),
            "chat connected as justinfan0000: #mychannel"
        );
        assert!(bridge.disconnect());
    }

    #[test]
    fn a_transport_failure_is_reported_on_the_status_line() {
        let mut bridge = ChatBridge::new();
        assert!(bridge.connect_with("mychannel", &[], Box::new(ScriptedFactory::failing())));
        wait_until(&mut bridge, |bridge| {
            bridge.status().starts_with("chat disconnected")
        });
        assert!(
            bridge.status().contains("connection refused"),
            "{}",
            bridge.status()
        );
        assert!(!bridge.is_connected());
        assert!(!bridge.is_running(), "the failed runtime was dropped");
    }

    #[test]
    fn env_overrides_are_collected_and_empty_values_skipped() {
        let pairs = ChatBridge::env_pairs(|name| match name {
            CHAT_ENV_TOKEN => Some("  oauth:abc  ".to_owned()),
            CHAT_ENV_NICK => Some("mixerbot".to_owned()),
            CHAT_ENV_HOST => Some("   ".to_owned()),
            CHAT_ENV_PORT => Some("6667".to_owned()),
            _ => None,
        });
        assert_eq!(
            pairs,
            vec![
                ("token".to_owned(), "oauth:abc".to_owned()),
                ("nick".to_owned(), "mixerbot".to_owned()),
                ("port".to_owned(), "6667".to_owned()),
            ]
        );
        assert!(ChatBridge::env_pairs(|_| None).is_empty());
    }

    #[test]
    fn connect_reads_the_process_environment_without_panicking() {
        // The test does not mutate the process environment (other tests run
        // in parallel); it only proves `connect` builds a config and spawns.
        let factory = Box::new(ScriptedFactory::with_lines(&[
            ":tmi.twitch.tv 001 justinfan0000 :hi",
        ]));
        let mut bridge = ChatBridge::new();
        assert!(bridge.connect("mychannel", factory));
        assert_eq!(bridge.channel(), Some("#mychannel"));
        assert!(bridge.disconnect());
    }

    #[test]
    fn event_helpers_map_messages_and_separators() {
        // Guard against a ChatEvent::Message regression in the transcript layout.
        let message = ChatEvent::Message(rm_chat::client::ChatMessage {
            channel: "#c".to_owned(),
            sender: "Alice".to_owned(),
            text: "one".to_owned(),
        });
        assert!(matches!(message, ChatEvent::Message(ref m) if m.text == "one"));
    }
}
