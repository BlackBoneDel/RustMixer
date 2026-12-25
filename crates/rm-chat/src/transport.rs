//! Transport abstraction for the chat connection.
//!
//! The connection loop ([`crate::client::ChatClient`]) only talks to a
//! [`ChatTransport`], which keeps the async code independent of any concrete
//! socket implementation:
//!
//! * The real TLS transport is compiled only with the `chat` feature and
//!   Windows, using the `tokio` runtime (thread #7 of §0.5; it never touches
//!   the audio engine).
//! * Tests use an in-memory transport so the handshake and the message loop
//!   can be exercised deterministically without a network.
//!
//! A transport exposes a framed line reader/writer: IRC is a line protocol and
//! every line ends in `\r\n`.

use crate::error::ChatError;
use std::collections::VecDeque;

/// Result of one non-blocking line read attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineRead {
    /// One complete line, without the trailing CRLF.
    Line(String),
    /// The peer closed the connection.
    Eof,
    /// No line is ready yet (the socket timed out); poll again later.
    WouldBlock,
}

/// One line-oriented chat connection.
///
/// Implementations own their I/O state; the client calls [`ChatTransport::send_line`]
/// and [`ChatTransport::read_line`] on one task only (no concurrent access).
pub trait ChatTransport: Send {
    /// Sends one line (the implementation appends CRLF and flushes).
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] when the underlying stream rejects the write.
    fn send_line(&mut self, line: &str) -> Result<(), ChatError>;

    /// Reads the next line without blocking past the transport's read timeout.
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] on a stream error and
    /// [`ChatError::LineTooLong`] when a line exceeds [`crate::MAX_LINE_BYTES`].
    fn read_line(&mut self) -> Result<LineRead, ChatError>;

    /// Closes the connection. Called once when the client stops.
    fn close(&mut self) {}
}

/// In-memory transport used by the tests and the offline harness.
///
/// The test drives both sides: it pushes server lines into `incoming` and
/// inspects `sent` for every line the client wrote.
#[derive(Debug, Default)]
pub struct MemoryTransport {
    /// Lines the client wrote, in order.
    pub sent: Vec<String>,
    /// Lines waiting to be read by the client.
    incoming: VecDeque<String>,
    /// Set to simulate a closed peer (`read_line` returns `None`).
    pub closed: bool,
    /// Set to simulate a write failure.
    pub fail_writes: bool,
}

impl MemoryTransport {
    /// Creates an empty transport.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues server lines for the client to read.
    pub fn push_incoming(&mut self, lines: &[&str]) {
        for line in lines {
            self.incoming.push_back((*line).to_owned());
        }
    }

    /// Marks the peer as closed after the queued lines are consumed.
    pub fn close_after_queue(&mut self) {
        self.closed = true;
    }

    /// Queues a "no data yet" poll result.
    pub fn push_would_block(&mut self) {
        self.incoming.push_back("\u{0}would-block".to_owned());
    }

    /// Returns the lines the client has written so far.
    #[must_use]
    pub fn sent_lines(&self) -> &[String] {
        &self.sent
    }
}

impl ChatTransport for MemoryTransport {
    fn send_line(&mut self, line: &str) -> Result<(), ChatError> {
        if self.fail_writes {
            return Err(ChatError::Io("simulated write failure".to_owned()));
        }
        self.sent.push(line.to_owned());
        Ok(())
    }

    fn read_line(&mut self) -> Result<LineRead, ChatError> {
        if let Some(line) = self.incoming.pop_front() {
            if line == "\u{0}would-block" {
                return Ok(LineRead::WouldBlock);
            }
            return Ok(LineRead::Line(line));
        }
        // Nothing queued: the peer is either closed or silent for this poll.
        if self.closed {
            Ok(LineRead::Eof)
        } else {
            Ok(LineRead::WouldBlock)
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
    clippy::unwrap_used
)]
mod tests {
    use super::{ChatTransport, LineRead, MemoryTransport};

    #[test]
    fn memory_transport_queues_and_records_lines() {
        let mut transport = MemoryTransport::new();
        transport.push_incoming(&["PING :x", "PRIVMSG #c :hi"]);
        assert_eq!(
            transport.read_line().expect("read"),
            LineRead::Line("PING :x".to_owned())
        );
        assert_eq!(
            transport.read_line().expect("read"),
            LineRead::Line("PRIVMSG #c :hi".to_owned())
        );
        // Queue empty and not closed: nothing ready yet.
        assert_eq!(transport.read_line().expect("read"), LineRead::WouldBlock);
        transport.push_would_block();
        assert_eq!(transport.read_line().expect("read"), LineRead::WouldBlock);

        transport.send_line("JOIN #c").expect("send");
        assert_eq!(transport.sent_lines(), &["JOIN #c".to_owned()]);

        transport.fail_writes = true;
        assert!(transport.send_line("JOIN #d").is_err());
        transport.fail_writes = false;
        transport.close_after_queue();
        assert_eq!(transport.read_line().expect("read"), LineRead::Eof);
        transport.close();
    }
}
