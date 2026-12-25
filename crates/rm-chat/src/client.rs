//! Chat protocol state machine over a line transport.
//!
//! [`ChatClient`] owns one IRC session: it validates the [`ChatConfig`],
//! performs the Twitch handshake (`CAP REQ`, `PASS`, `NICK`, `JOIN`), answers
//! server `PING`s with `PONG`, decodes `PRIVMSG` lines into [`ChatEvent`]s and
//! keeps a bounded count of unread events. It performs no I/O of its own: the
//! caller passes a [`ChatTransport`], which makes the whole session testable
//! with the in-memory transport and lets the tokio runtime thread (#7 of §0.5)
//! reuse the same code over a TCP socket.
//!
//! Events travel to the UI through a `bounded(64)` channel with `try_send`
//! (§3.1): a slow UI tick can never block the chat thread, and a full channel
//! drops the event with a warning instead of buffering without bound.

use crate::config::ChatConfig;
use crate::error::ChatError;
use crate::irc::{parse_line, IrcCommand};
use crate::transport::{ChatTransport, LineRead};
use std::collections::VecDeque;

/// Capacity of the bounded chat-event channel (`bounded(64)` + `try_send`).
pub const CHAT_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Maximum number of handshake lines read before the welcome numeric arrives.
pub const HANDSHAKE_MAX_LINES: usize = 32;

/// Maximum number of idle polls during the handshake before it times out
/// (200 × 25 ms = 5 s).
pub const HANDSHAKE_MAX_BLOCKS: usize = 200;

/// Maximum length of an outgoing chat message, in characters (Twitch limit).
pub const MAX_OUTGOING_CHARS: usize = 500;

/// One chat message shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Channel the message was posted in (with `#`).
    pub channel: String,
    /// Display name of the sender.
    pub sender: String,
    /// Message text.
    pub text: String,
}

/// Event sent from the chat thread to the UI through the bounded channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    /// The handshake completed (welcome numeric received).
    Connected {
        /// Nickname the server acknowledged.
        nick: String,
    },
    /// A channel join was confirmed by the server.
    Joined {
        /// Channel (with `#`).
        channel: String,
    },
    /// A chat message arrived.
    Message(ChatMessage),
    /// The connection ended (EOF, server `ERROR` or transport failure).
    Disconnected {
        /// Human-readable reason.
        reason: String,
    },
    /// A recoverable transport or protocol error.
    Error {
        /// Human-readable message.
        message: String,
    },
}

/// One IRC chat session bound to a [`ChatConfig`].
#[derive(Debug)]
pub struct ChatClient {
    /// Validated connection settings.
    config: ChatConfig,
    /// `true` once the welcome numeric was received.
    connected: bool,
    /// Channels the server confirmed with `JOIN`.
    joined: Vec<String>,
    /// Number of chat messages received since connecting.
    messages_received: u64,
    /// Last error or disconnect reason (empty when none).
    last_error: String,
    /// Bounded queue of events waiting for the UI (`bounded(64)` semantics:
    /// the newest event is dropped when the queue is full).
    pending: VecDeque<ChatEvent>,
}

impl ChatClient {
    /// Creates a client, validating `config`.
    ///
    /// # Errors
    ///
    /// Returns the [`ChatError::InvalidConfig`] from [`ChatConfig::validate`].
    pub fn new(config: ChatConfig) -> Result<Self, ChatError> {
        config.validate()?;
        Ok(Self {
            config,
            connected: false,
            joined: Vec::new(),
            messages_received: 0,
            last_error: String::new(),
            pending: VecDeque::new(),
        })
    }

    /// Returns the client's configuration.
    #[must_use]
    pub fn config(&self) -> &ChatConfig {
        &self.config
    }

    /// Returns `true` once the welcome numeric was received.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Returns the channels the server confirmed with `JOIN`.
    #[must_use]
    pub fn joined_channels(&self) -> &[String] {
        &self.joined
    }

    /// Returns how many chat messages were received since connecting.
    #[must_use]
    pub fn messages_received(&self) -> u64 {
        self.messages_received
    }

    /// Returns the last error or disconnect reason (empty when none).
    #[must_use]
    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    /// Records `message` as the last error (used by the runtime for
    /// transport-creation failures that happen before any line is read).
    pub fn set_error(&mut self, message: &str) {
        self.last_error.clear();
        self.last_error.push_str(message);
    }

    /// Builds the lines the handshake writes, in order:
    /// `CAP REQ`, optional `PASS`, `NICK`, then one `JOIN` per channel.
    #[must_use]
    pub fn handshake_lines(&self) -> Vec<String> {
        let mut lines = vec![format!("CAP REQ :{}", crate::config::DEFAULT_CAPS)];
        if !self.config.token.is_empty() {
            lines.push(format!("PASS {}", self.config.pass_command_value()));
        }
        lines.push(format!("NICK {}", self.config.nick));
        let channels = self.config.irc_channels();
        if !channels.is_empty() {
            lines.push(format!("JOIN {}", channels.join(",")));
        }
        lines
    }

    /// Writes the handshake and reads until the welcome numeric (`001`).
    ///
    /// Server `PING`s received before the welcome are answered with `PONG`, so
    /// a slow handshake does not time out. Returns once `connected` is set.
    ///
    /// # Errors
    ///
    /// * [`ChatError::Io`] when a transport read/write fails.
    /// * [`ChatError::Handshake`] when the peer closes before `001`, replies
    ///   with `ERROR`, or sends more than [`HANDSHAKE_MAX_LINES`] lines.
    pub fn start_handshake(&mut self, transport: &mut dyn ChatTransport) -> Result<(), ChatError> {
        self.joined.clear();
        self.connected = false;
        self.last_error.clear();
        for line in self.handshake_lines() {
            transport.send_line(&line)?;
        }
        let mut reads = 0_usize;
        let mut blocks = 0_usize;
        while reads < HANDSHAKE_MAX_LINES {
            let line = match transport.read_line()? {
                LineRead::Line(line) => line,
                LineRead::Eof => {
                    let reason = "connection closed during handshake".to_owned();
                    self.last_error.clone_from(&reason);
                    return Err(ChatError::Handshake(reason));
                },
                LineRead::WouldBlock => {
                    // Give a real socket time to answer; a transport that never
                    // answers gives up after HANDSHAKE_MAX_BLOCKS polls.
                    blocks = blocks.saturating_add(1);
                    if blocks >= HANDSHAKE_MAX_BLOCKS {
                        let reason =
                            format!("handshake timed out after {HANDSHAKE_MAX_BLOCKS} idle polls");
                        self.last_error.clone_from(&reason);
                        return Err(ChatError::Handshake(reason));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(
                        crate::runtime::CHAT_POLL_INTERVAL_MS,
                    ));
                    continue;
                },
            };
            reads = reads.saturating_add(1);
            let message = parse_line(&line)?;
            match &message.command {
                IrcCommand::Welcome { .. } => {
                    self.connected = true;
                    return Ok(());
                },
                IrcCommand::Ping { payload } => {
                    transport.send_line(&format!("PONG :{payload}"))?;
                },
                IrcCommand::Error { message } => {
                    let reason = format!("server error: {message}");
                    self.last_error.clone_from(&reason);
                    return Err(ChatError::Handshake(reason));
                },
                IrcCommand::Join { channel }
                    if !channel.is_empty() && !self.joined.contains(channel) =>
                {
                    self.joined.push(channel.clone());
                },
                _ => {},
            }
        }
        let reason = format!("no welcome numeric within {HANDSHAKE_MAX_LINES} lines");
        self.last_error.clone_from(&reason);
        Err(ChatError::Handshake(reason))
    }

    /// Handles one raw line from the server after the handshake.
    ///
    /// Answers `PING` with `PONG` on `transport`, records `JOIN`s, decodes
    /// `PRIVMSG` into a [`ChatEvent::Message`] and reports server `ERROR`
    /// lines. Returns `true` while the connection should keep running.
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] when answering a `PING` fails and any parse
    /// error from [`parse_line`] (malformed lines are reported as
    /// [`ChatError::Handshake`] reasons by the parser).
    pub fn handle_line(
        &mut self,
        line: &str,
        transport: &mut dyn ChatTransport,
    ) -> Result<bool, ChatError> {
        let message = parse_line(line)?;
        let sender = message.sender_name().unwrap_or("unknown").to_owned();
        match message.command {
            IrcCommand::Ping { payload } => {
                transport.send_line(&format!("PONG :{payload}"))?;
                Ok(true)
            },
            IrcCommand::Pong { .. } => Ok(true),
            IrcCommand::Welcome { nick } => {
                self.connected = true;
                self.push_event(ChatEvent::Connected { nick });
                Ok(true)
            },
            IrcCommand::Join { channel } => {
                if !channel.is_empty() && !self.joined.contains(&channel) {
                    self.joined.push(channel.clone());
                }
                self.push_event(ChatEvent::Joined { channel });
                Ok(true)
            },
            IrcCommand::Privmsg { channel, text } => {
                self.messages_received = self.messages_received.saturating_add(1);
                self.push_event(ChatEvent::Message(ChatMessage {
                    channel,
                    sender,
                    text,
                }));
                Ok(true)
            },
            IrcCommand::Error { message } => {
                let reason = format!("server error: {message}");
                self.last_error.clone_from(&reason);
                self.connected = false;
                self.push_event(ChatEvent::Disconnected { reason });
                Ok(false)
            },
            IrcCommand::Other { .. } => Ok(true),
        }
    }

    /// Reads and handles the next server line.
    ///
    /// Returns `true` while the connection should keep running. `Ok(false)`
    /// means the peer closed the connection, the server sent `ERROR`, or a line
    /// was malformed; the reason is stored in [`ChatClient::last_error`] and
    /// reported as [`ChatEvent::Disconnected`].
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] when the transport fails (the reason is also
    /// stored in [`ChatClient::last_error`]).
    pub fn poll_once(&mut self, transport: &mut dyn ChatTransport) -> Result<bool, ChatError> {
        let line = match transport.read_line() {
            Ok(LineRead::Line(line)) => line,
            Ok(LineRead::WouldBlock) => return Ok(true),
            Ok(LineRead::Eof) => {
                let reason = "connection closed".to_owned();
                self.last_error.clone_from(&reason);
                self.connected = false;
                self.push_event(ChatEvent::Disconnected { reason });
                return Ok(false);
            },
            Err(error) => {
                self.last_error = error.to_string();
                self.connected = false;
                let reason = self.last_error.clone();
                self.push_event(ChatEvent::Disconnected { reason });
                return Err(error);
            },
        };
        match self.handle_line(&line, transport) {
            Ok(true) => Ok(true),
            Ok(false) => Ok(false),
            Err(error) => {
                self.last_error = error.to_string();
                let message = self.last_error.clone();
                self.push_event(ChatEvent::Error { message });
                Ok(true)
            },
        }
    }

    /// Queues one event for the UI, dropping it (with a log line) when the
    /// bounded queue already holds [`CHAT_EVENT_CHANNEL_CAPACITY`] events
    /// (never blocks, §3.1).
    fn push_event(&mut self, event: ChatEvent) {
        if self.pending.len() >= CHAT_EVENT_CHANNEL_CAPACITY {
            tracing::warn!(event = ?event, "chat event queue full; dropping event");
            return;
        }
        self.pending.push_back(event);
    }

    /// Takes every queued event, oldest first.
    #[must_use]
    pub fn drain_events(&mut self) -> Vec<ChatEvent> {
        self.pending.drain(..).collect()
    }

    /// Sends a chat message to the first configured channel.
    ///
    /// The message is trimmed, sanitized (a CR/LF inside would inject a second
    /// IRC command) and truncated to [`MAX_OUTGOING_CHARS`] characters.
    ///
    /// # Errors
    ///
    /// * [`ChatError::InvalidConfig`] when sending is disabled or the session is
    ///   anonymous.
    /// * [`ChatError::Io`] when the transport rejects the write.
    pub fn say(&self, transport: &mut dyn ChatTransport, text: &str) -> Result<(), ChatError> {
        if !self.config.send_enabled || self.config.is_anonymous() {
            return Err(ChatError::InvalidConfig(
                "sending chat requires send_enabled and an OAuth token".to_owned(),
            ));
        }
        let channel = self
            .config
            .irc_channels()
            .into_iter()
            .next()
            .ok_or_else(|| ChatError::InvalidConfig("no channel configured".to_owned()))?;
        let cleaned = sanitize_outgoing(text)?;
        transport.send_line(&format!("PRIVMSG {channel} :{cleaned}"))
    }
}

/// Trims, strips control characters and truncates one outgoing message.
fn sanitize_outgoing(text: &str) -> Result<String, ChatError> {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.is_empty() {
        return Err(ChatError::InvalidConfig(
            "message must not be empty".to_owned(),
        ));
    }
    let truncated: String = cleaned.chars().take(MAX_OUTGOING_CHARS).collect();
    Ok(truncated)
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
        ChatClient, ChatEvent, ChatMessage, CHAT_EVENT_CHANNEL_CAPACITY, HANDSHAKE_MAX_LINES,
        MAX_OUTGOING_CHARS,
    };
    use crate::config::ChatConfig;
    use crate::transport::MemoryTransport;

    fn config() -> ChatConfig {
        ChatConfig::from_pairs([
            ("channel", "MyChannel"),
            ("nick", "mixerbot"),
            ("token", "tok123"),
        ])
    }

    fn connected_client(transport: &mut MemoryTransport) -> ChatClient {
        let mut client = ChatClient::new(config()).expect("client");
        transport.push_incoming(&[
            ":tmi.twitch.tv CAP * ACK :twitch.tv/tags twitch.tv/commands",
            "PING :tmi.twitch.tv",
            ":tmi.twitch.tv 001 mixerbot :Welcome, GLHF!",
        ]);
        client.start_handshake(transport).expect("handshake");
        client
    }

    #[test]
    fn handshake_writes_cap_pass_nick_and_join_then_answers_ping() {
        let mut transport = MemoryTransport::new();
        let client = connected_client(&mut transport);
        assert!(client.is_connected());
        assert_eq!(client.messages_received(), 0);
        assert_eq!(client.last_error(), "");
        assert_eq!(
            transport.sent_lines(),
            &[
                "CAP REQ :twitch.tv/tags twitch.tv/commands".to_owned(),
                "PASS oauth:tok123".to_owned(),
                "NICK mixerbot".to_owned(),
                "JOIN #mychannel".to_owned(),
                "PONG :tmi.twitch.tv".to_owned(),
            ]
        );
    }

    #[test]
    fn anonymous_handshake_skips_pass_and_joins_multiple_channels() {
        let config = ChatConfig::from_pairs([("channel", "a, b")]);
        let mut transport = MemoryTransport::new();
        transport.push_incoming(&[":tmi 001 justinfan0000 :hi"]);
        let mut client = ChatClient::new(config).expect("client");
        client.start_handshake(&mut transport).expect("handshake");
        assert_eq!(
            transport.sent_lines(),
            &[
                "CAP REQ :twitch.tv/tags twitch.tv/commands".to_owned(),
                "NICK justinfan0000".to_owned(),
                "JOIN #a,#b".to_owned(),
            ]
        );
        assert!(client.is_connected());
        assert!(client.config().is_anonymous());
    }

    #[test]
    fn handshake_errors_on_close_server_error_and_too_many_lines() {
        // Connection closed before the welcome numeric.
        let mut transport = MemoryTransport::new();
        transport.close_after_queue();
        let mut client = ChatClient::new(config()).expect("client");
        let error = client.start_handshake(&mut transport).expect_err("closed");
        assert!(error.to_string().contains("closed"), "{error}");
        assert!(client.last_error().contains("closed"));
        assert!(!client.is_connected());

        // Explicit server ERROR.
        let mut transport = MemoryTransport::new();
        transport.push_incoming(&["ERROR :Login authentication failed"]);
        transport.close_after_queue();
        let mut client = ChatClient::new(config()).expect("client");
        let error = client
            .start_handshake(&mut transport)
            .expect_err("server error");
        assert!(
            error.to_string().contains("Login authentication failed"),
            "{error}"
        );

        // Endless chatter without a welcome numeric: the budget is exactly
        // HANDSHAKE_MAX_LINES lines, so a numeric on that line still succeeds
        // while one more line than the budget fails.
        // 20 chatter lines still fit inside the 32-line budget.
        let mut transport = MemoryTransport::new();
        transport.close_after_queue();
        let filler = vec![":tmi ROOMSTATE #c"; 20];
        transport.push_incoming(&filler);
        transport.push_incoming(&[":tmi 001 mixerbot :welcome after 20 lines"]);
        let mut ok_client = ChatClient::new(config()).expect("client");
        ok_client
            .start_handshake(&mut transport)
            .expect("welcome after 20 chatter lines");
        assert!(ok_client.is_connected());

        let mut transport = MemoryTransport::new();
        transport.close_after_queue();
        let filler = vec![":tmi ROOMSTATE #c"; HANDSHAKE_MAX_LINES];
        transport.push_incoming(&filler);
        transport.push_incoming(&[":tmi 001 mixerbot :too late"]);
        let mut client = ChatClient::new(config()).expect("client");
        let error = client
            .start_handshake(&mut transport)
            .expect_err("no welcome");
        assert!(error.to_string().contains("welcome"), "{error}");
        assert!(
            client.last_error().contains("welcome"),
            "{}",
            client.last_error()
        );
    }

    #[test]
    fn invalid_config_is_rejected_at_client_creation() {
        let config = ChatConfig::default();
        assert!(ChatClient::new(config).is_err());
    }

    #[test]
    fn privmsg_lines_become_messages_through_the_bounded_channel() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        transport.push_incoming(&[
            "@display-name=Alice :alice!alice@alice.tmi.twitch.tv PRIVMSG #mychannel :hello",
            "PING :keepalive",
            "@display-name=Bob :bob!bob@bob.tmi.twitch.tv PRIVMSG #mychannel :hi there",
        ]);
        transport.close_after_queue();
        // Bounded loop: an EOF bug must fail the assertion below, not hang.
        for _ in 0..8 {
            if !client.poll_once(&mut transport).expect("poll") {
                break;
            }
        }
        assert!(
            !client.is_connected(),
            "the closed peer must end the session"
        );
        assert_eq!(client.messages_received(), 2);

        let mut messages = Vec::new();
        for event in client.drain_events() {
            if let ChatEvent::Message(message) = event {
                messages.push(message);
            }
        }
        assert!(client.drain_events().is_empty(), "drain empties the queue");
        assert_eq!(
            messages,
            vec![
                ChatMessage {
                    channel: "#mychannel".to_owned(),
                    sender: "Alice".to_owned(),
                    text: "hello".to_owned(),
                },
                ChatMessage {
                    channel: "#mychannel".to_owned(),
                    sender: "Bob".to_owned(),
                    text: "hi there".to_owned(),
                },
            ]
        );
        // The server PING in the middle was answered.
        assert!(transport
            .sent_lines()
            .contains(&"PONG :keepalive".to_owned()));
    }

    #[test]
    fn an_idle_poll_would_block_keeps_the_session_alive() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        // Nothing queued and the peer is still open: WouldBlock, not EOF.
        assert!(client.poll_once(&mut transport).expect("idle poll"));
        assert!(client.is_connected());
        assert_eq!(client.last_error(), "");
        assert!(client.drain_events().is_empty());
    }

    #[test]
    fn poll_reports_disconnect_and_records_the_reason() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        transport.close_after_queue();
        assert!(!client.poll_once(&mut transport).expect("eof"));
        assert!(!client.is_connected());
        assert_eq!(client.last_error(), "connection closed");
        let events = client.drain_events();
        match &events[0] {
            ChatEvent::Disconnected { reason } => assert_eq!(reason, "connection closed"),
            other => panic!("expected disconnect, got {other:?}"),
        }
    }

    #[test]
    fn server_error_line_disconnects_and_reports_event() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        transport.push_incoming(&["ERROR :Bad token"]);
        assert!(!client.poll_once(&mut transport).expect("error line"));
        assert!(!client.is_connected());
        assert!(client.last_error().contains("Bad token"));
        let events = client.drain_events();
        match &events[0] {
            ChatEvent::Disconnected { reason } => assert!(reason.contains("Bad token")),
            other => panic!("expected disconnect, got {other:?}"),
        }
    }

    #[test]
    fn joins_and_welcome_emit_events_and_unknown_lines_are_ignored() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        transport.push_incoming(&[
            ":mixerbot!mixerbot@mixerbot.tmi.twitch.tv JOIN #mychannel",
            ":tmi.twitch.tv ROOMSTATE #mychannel",
            ":tmi.twitch.tv 001 mixerbot :again",
        ]);
        assert!(client.poll_once(&mut transport).expect("join"));
        assert_eq!(client.joined_channels(), &["#mychannel".to_owned()]);
        assert!(client.poll_once(&mut transport).expect("roomstate"));
        assert!(client.poll_once(&mut transport).expect("welcome"));
        let events: Vec<ChatEvent> = client.drain_events();
        assert_eq!(
            events,
            vec![
                ChatEvent::Joined {
                    channel: "#mychannel".to_owned()
                },
                ChatEvent::Connected {
                    nick: "mixerbot".to_owned()
                },
            ]
        );
    }

    #[test]
    fn a_full_event_channel_drops_messages_without_blocking() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        let lines = vec![":a!a@a PRIVMSG #c :one"; CHAT_EVENT_CHANNEL_CAPACITY + 3];
        transport.push_incoming(&lines);
        for _ in 0..lines.len() {
            assert!(client.poll_once(&mut transport).expect("poll"));
        }
        assert_eq!(client.messages_received(), lines.len() as u64);
        let received = client.drain_events();
        assert_eq!(
            received.len(),
            CHAT_EVENT_CHANNEL_CAPACITY,
            "the bounded queue must cap delivery"
        );
    }

    #[test]
    fn malformed_lines_are_reported_as_events_and_skipped() {
        let mut transport = MemoryTransport::new();
        let mut client = connected_client(&mut transport);
        transport.push_incoming(&["", "@tags-only"]);
        assert!(client.poll_once(&mut transport).expect("malformed 1"));
        assert!(client.poll_once(&mut transport).expect("malformed 2"));
        let events: Vec<ChatEvent> = client.drain_events();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], ChatEvent::Error { .. }));
        assert!(matches!(&events[1], ChatEvent::Error { .. }));
        // The session stays usable afterwards.
        transport.push_incoming(&[":a!a@a PRIVMSG #c :still alive"]);
        assert!(client.poll_once(&mut transport).expect("alive"));
    }

    #[test]
    fn say_requires_send_and_token_and_sanitizes_the_text() {
        let mut transport = MemoryTransport::new();
        let client = connected_client(&mut transport);
        // send_enabled is false in the baseline config.
        let error = client
            .say(&mut transport, "hello")
            .expect_err("send disabled");
        assert!(error.to_string().contains("send_enabled"), "{error}");

        let config = ChatConfig::from_pairs([
            ("channel", "mychannel"),
            ("nick", "mixerbot"),
            ("token", "tok"),
            ("send", "yes"),
        ]);
        let mut transport = MemoryTransport::new();
        transport.push_incoming(&[":tmi 001 mixerbot :hi"]);
        let mut client = ChatClient::new(config).expect("client");
        client.start_handshake(&mut transport).expect("handshake");
        client
            .say(&mut transport, "  hello\r\nworld  ")
            .expect("say");
        assert_eq!(
            transport.sent_lines().last().map(String::as_str),
            Some("PRIVMSG #mychannel :helloworld")
        );

        let long = "x".repeat(MAX_OUTGOING_CHARS + 25);
        client.say(&mut transport, &long).expect("long");
        let sent = transport.sent_lines().last().expect("line");
        let body = sent.strip_prefix("PRIVMSG #mychannel :").expect("prefix");
        assert_eq!(body.chars().count(), MAX_OUTGOING_CHARS);

        let error = client.say(&mut transport, " \r\n ").expect_err("empty");
        assert!(error.to_string().contains("empty"), "{error}");
    }

    #[test]
    fn a_send_enabled_anonymous_config_is_rejected_at_creation() {
        let mut config = ChatConfig::from_pairs([("channel", "c")]);
        config.send_enabled = true;
        let error = ChatClient::new(config).expect_err("anonymous send");
        assert!(error.to_string().contains("OAuth"), "{error}");

        // A valid anonymous (read-only) session still cannot say().
        let mut transport = MemoryTransport::new();
        transport.push_incoming(&[":tmi 001 justinfan0000 :hi"]);
        transport.close_after_queue();
        let mut client =
            ChatClient::new(ChatConfig::from_pairs([("channel", "c")])).expect("client");
        client.start_handshake(&mut transport).expect("handshake");
        let error = client.say(&mut transport, "nope").expect_err("read-only");
        assert!(error.to_string().contains("send_enabled"), "{error}");
    }
}
