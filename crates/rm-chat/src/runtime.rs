//! Tokio runtime for the chat session (thread #7 of §0.5, feature `chat`).
//!
//! The runtime is strictly isolated from the audio engine: it owns its own
//! thread named `rm-chat`, talks only to a [`ChatTransport`] and hands
//! events to the UI through a bounded `tokio::sync::mpsc` channel (capacity
//! [`crate::CHAT_EVENT_CHANNEL_CAPACITY`], `try_send` on the producer side).
//! Nothing in this module can reach `rm-audio`, and a chat failure only sets
//! the runtime's `last_error`.
//!
//! [`ChatRuntime::spawn`] validates the config, starts the runtime on a
//! dedicated std thread (so the audio threads never share a scheduler with
//! it), runs the handshake and then polls the transport once per
//! [`CHAT_POLL_INTERVAL_MS`] until the peer closes, the server sends `ERROR`
//! or [`ChatRuntime::stop`] is called.

use crate::client::{ChatClient, ChatEvent};
use crate::config::ChatConfig;
use crate::error::ChatError;
use crate::transport::ChatTransport;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// How often the chat loop polls the transport, in milliseconds.
pub const CHAT_POLL_INTERVAL_MS: u64 = 25;

/// Creates one transport for a chat session (a TLS socket in production, an
/// in-memory script in tests).
pub trait TransportFactory: Send {
    /// Opens a transport to `config`'s endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] when the connection cannot be opened.
    fn create(&mut self, config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError>;
}

/// Handle to the running chat session (thread #7).
pub struct ChatRuntime {
    /// Events from the chat thread, bounded to [`crate::CHAT_EVENT_CHANNEL_CAPACITY`].
    events: mpsc::Receiver<ChatEvent>,
    /// Stop flag: 0 = run, 1 = stop. `Release`/`Acquire`.
    stop: Arc<AtomicU32>,
    /// Join handle of the dedicated runtime thread.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for ChatRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatRuntime")
            .field("running", &(self.stop.load(Ordering::Acquire) == 0))
            .finish()
    }
}

impl ChatRuntime {
    /// Starts a chat session on its own Tokio runtime thread.
    ///
    /// The handshake runs inside the runtime; its outcome is delivered as the
    /// first [`ChatEvent`] (`Connected` on success, `Disconnected { reason }`
    /// on failure) so the caller never blocks on the network.
    ///
    /// # Errors
    ///
    /// Returns the [`ChatError`] produced by [`ChatClient::new`] (invalid
    /// config) or [`ChatError::Io`] when the runtime thread cannot be spawned.
    pub fn spawn(
        config: ChatConfig,
        mut factory: Box<dyn TransportFactory>,
    ) -> Result<Self, ChatError> {
        // Validate synchronously: a bad config never starts a thread.
        let client = ChatClient::new(config.clone())?;
        let (tx, rx) = mpsc::channel(crate::CHAT_EVENT_CHANNEL_CAPACITY);
        let stop = Arc::new(AtomicU32::new(0));
        let stop_for_thread = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("rm-chat".to_owned())
            .spawn(move || chat_thread_main(client, factory.as_mut(), &tx, &stop_for_thread))
            .map_err(|error| ChatError::Io(format!("chat thread spawn: {error}")))?;

        Ok(Self {
            events: rx,
            stop,
            thread: Some(thread),
        })
    }

    /// Returns `true` while the chat thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stop.load(Ordering::Acquire) == 0
    }

    /// Non-blocking read of the next event (the UI timer calls this).
    #[must_use]
    pub fn try_recv(&mut self) -> Option<ChatEvent> {
        self.events.try_recv().ok()
    }

    /// Drains every queued event, oldest first.
    #[must_use]
    pub fn drain(&mut self) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            events.push(event);
        }
        events
    }

    /// Asks the chat thread to stop and waits for it to finish.
    pub fn stop(mut self) {
        self.shutdown();
    }

    /// Signals the stop flag and joins the thread.
    fn shutdown(&mut self) {
        self.stop.store(1, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ChatRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Body of the `rm-chat` thread: builds the Tokio runtime and runs the session.
fn chat_thread_main(
    mut client: ChatClient,
    factory: &mut dyn TransportFactory,
    events: &mpsc::Sender<ChatEvent>,
    stop: &Arc<AtomicU32>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_time()
        .thread_name("rm-chat-rt")
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = events.try_send(ChatEvent::Disconnected {
                reason: format!("tokio runtime unavailable: {error}"),
            });
            return;
        },
    };

    runtime.block_on(async move {
        let config = client.config().clone();
        let mut transport = match tokio::task::block_in_place(|| factory.create(&config)) {
            Ok(transport) => transport,
            Err(error) => {
                client.set_error(&error.to_string());
                let _ = events.try_send(ChatEvent::Disconnected {
                    reason: error.to_string(),
                });
                return;
            },
        };

        // Handshake first; the welcome numeric becomes the `Connected` event.
        let handshake = tokio::task::block_in_place(|| {
            let result = client.start_handshake(&mut *transport);
            if result.is_ok() {
                let nick = config.nick.clone();
                let _ = events.try_send(ChatEvent::Connected { nick });
            }
            result
        });
        if let Err(error) = handshake {
            let _ = events.try_send(ChatEvent::Disconnected {
                reason: error.to_string(),
            });
            return;
        }

        loop {
            if stop.load(Ordering::Acquire) != 0 {
                tokio::task::block_in_place(|| transport.close());
                let _ = events.try_send(ChatEvent::Disconnected {
                    reason: "chat stopped".to_owned(),
                });
                return;
            }
            let keep_running =
                tokio::task::block_in_place(|| match client.poll_once(&mut *transport) {
                    Ok(keep_running) => keep_running,
                    Err(error) => {
                        let _ = events.try_send(ChatEvent::Disconnected {
                            reason: error.to_string(),
                        });
                        false
                    },
                });
            // Forward the events the poll produced (bounded, drop on full).
            for event in client.drain_events() {
                let _ = events.try_send(event);
            }
            if !keep_running {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(CHAT_POLL_INTERVAL_MS)).await;
        }
    });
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
    use super::{ChatRuntime, TransportFactory};
    use crate::client::{ChatEvent, ChatMessage};
    use crate::config::ChatConfig;
    use crate::error::ChatError;
    use crate::transport::{ChatTransport, LineRead, MemoryTransport};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Factory that hands out one scripted memory transport and records what
    /// the client wrote into it.
    #[derive(Clone)]
    struct ScriptedFactory {
        sessions: Arc<Mutex<VecDeque<Vec<String>>>>,
        fail: bool,
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptedFactory {
        fn with_session(lines: &[&str]) -> Self {
            let mut queue = VecDeque::new();
            queue.push_back(lines.iter().map(|line| (*line).to_owned()).collect());
            Self {
                sessions: Arc::new(Mutex::new(queue)),
                fail: false,
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn failing() -> Self {
            Self {
                sessions: Arc::new(Mutex::new(VecDeque::new())),
                fail: true,
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn sent(&self) -> Vec<String> {
            self.sent.lock().expect("lock").clone()
        }
    }

    /// Memory transport that keeps its sent lines in a shared buffer so the
    /// test can assert on what the runtime thread wrote.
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

        fn close(&mut self) {
            self.inner.close();
        }
    }

    impl TransportFactory for ScriptedFactory {
        fn create(&mut self, _config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError> {
            if self.fail {
                return Err(ChatError::Io("connection refused".to_owned()));
            }
            let lines = self
                .sessions
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_default();
            let mut inner = MemoryTransport::new();
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            inner.push_incoming(&refs);
            inner.close_after_queue();
            Ok(Box::new(RecordingTransport {
                inner,
                sent: Arc::clone(&self.sent),
            }))
        }
    }

    fn config() -> ChatConfig {
        ChatConfig::from_pairs([
            ("channel", "mychannel"),
            ("nick", "mixerbot"),
            ("token", "tok"),
        ])
    }

    fn collect_until(
        runtime: &mut ChatRuntime,
        done: impl Fn(&[ChatEvent]) -> bool,
    ) -> Vec<ChatEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        while Instant::now() < deadline {
            events.extend(runtime.drain());
            if done(&events) {
                return events;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        events
    }

    #[test]
    fn runtime_connects_delivers_messages_and_ends_on_close() {
        let factory = ScriptedFactory::with_session(&[
            ":tmi.twitch.tv 001 mixerbot :Welcome",
            "PING :keepalive",
            "@display-name=Alice :alice!alice@alice.tmi.twitch.tv PRIVMSG #mychannel :hello",
        ]);
        let sent = factory.sent.clone();
        let mut runtime = ChatRuntime::spawn(config(), Box::new(factory)).expect("spawn");
        assert!(runtime.is_running());
        let events = collect_until(&mut runtime, |events| {
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Disconnected { .. }))
        });
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Connected { nick } if nick == "mixerbot")),
            "{events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                ChatEvent::Message(ChatMessage { sender, text, .. })
                    if sender == "Alice" && text == "hello"
            )),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Disconnected { reason } if reason == "connection closed")),
            "{events:?}"
        );
        let written = sent.lock().expect("lock").clone();
        assert!(
            written.contains(&"JOIN #mychannel".to_owned()),
            "{written:?}"
        );
        assert!(
            written.contains(&"PONG :keepalive".to_owned()),
            "{written:?}"
        );
        runtime.stop();
    }

    #[test]
    fn runtime_reports_connection_failures_and_bad_configs() {
        let bad = ChatConfig::default();
        assert!(ChatRuntime::spawn(
            bad,
            Box::new(ScriptedFactory::with_session(&[
                ":tmi.twitch.tv 001 justinfan0000 :hi"
            ]))
        )
        .is_err());

        let mut runtime =
            ChatRuntime::spawn(config(), Box::new(ScriptedFactory::failing())).expect("spawn");
        let events = collect_until(&mut runtime, |events| {
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Disconnected { .. }))
        });
        assert!(
            events.iter().any(|event| matches!(
                event,
                ChatEvent::Disconnected { reason } if reason.contains("connection refused")
            )),
            "{events:?}"
        );
        runtime.stop();
    }

    #[test]
    fn a_handshake_rejected_by_the_server_ends_the_runtime_without_connecting() {
        let mut runtime = ChatRuntime::spawn(
            config(),
            Box::new(ScriptedFactory::with_session(&["ERROR :Bad token"])),
        )
        .expect("spawn");
        let events = collect_until(&mut runtime, |events| {
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Disconnected { .. }))
        });
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Disconnected { reason } if reason.contains("Bad token"))),
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ChatEvent::Connected { .. })),
            "{events:?}"
        );
        runtime.stop();
    }

    #[test]
    fn stopping_the_runtime_joins_the_thread_and_is_idempotent() {
        let mut runtime = ChatRuntime::spawn(
            config(),
            Box::new(ScriptedFactory::with_session(&[":tmi 001 mixerbot :hi"])),
        )
        .expect("spawn");
        let _ = collect_until(&mut runtime, |events| {
            events
                .iter()
                .any(|event| matches!(event, ChatEvent::Disconnected { .. }))
        });
        // Dropping the runtime (or stopping it) joins the thread quickly.
        let started = Instant::now();
        runtime.stop();
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
