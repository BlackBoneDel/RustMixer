//! Plain TCP transport for the Twitch IRC connection (feature `chat`).
//!
//! [`TcpTransport`] implements [`ChatTransport`] over [`std::net::TcpStream`]
//! with a short read timeout so [`ChatTransport::read_line`] never blocks the
//! chat thread for longer than [`crate::runtime::CHAT_POLL_INTERVAL_MS`]. It
//! performs blocking socket I/O only inside the `rm-chat` thread (thread #7 of
//! §0.5) and never touches the audio engine.
//!
//! Deviation (see `docs/implementation-notes.md`): Twitch serves IRC over TLS
//! on port 6697; the offline workspace has no vendored TLS crate yet, so this
//! transport speaks plain TCP. The default endpoint stays `irc.chat.twitch.tv`
//! with port overridable (`host`/`port` config keys), and a TLS wrapper can be
//! layered on this same line framing without touching the client logic.

use crate::config::ChatConfig;
use crate::error::ChatError;
use crate::irc::MAX_LINE_BYTES;
use crate::transport::{ChatTransport, LineRead};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Connect timeout for opening the socket.
pub const CONNECT_TIMEOUT_MS: u64 = 5_000;

/// Read timeout: matches the chat poll interval so `read_line` never parks.
pub const READ_TIMEOUT_MS: u64 = crate::runtime::CHAT_POLL_INTERVAL_MS;

/// Line-oriented TCP connection to the IRC endpoint.
#[derive(Debug)]
pub struct TcpTransport {
    /// Buffered reader over the cloned stream handle.
    reader: BufReader<TcpStream>,
    /// Writer half (a second handle to the same socket).
    writer: TcpStream,
    /// `true` after the peer closed the connection.
    eof: bool,
}

impl TcpTransport {
    /// Connects to `config.host:config.port` with the configured timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] when the address does not resolve, the
    /// connect times out or the socket options cannot be applied.
    pub fn connect(config: &ChatConfig) -> Result<Self, ChatError> {
        let address = format!("{}:{}", config.host, config.port);
        let stream = TcpStream::connect(&address)
            .map_err(|error| ChatError::Io(format!("connect {address}: {error}")))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)))
            .map_err(|error| ChatError::Io(format!("read timeout: {error}")))?;
        stream
            .set_write_timeout(Some(Duration::from_millis(CONNECT_TIMEOUT_MS)))
            .map_err(|error| ChatError::Io(format!("write timeout: {error}")))?;
        let writer = stream
            .try_clone()
            .map_err(|error| ChatError::Io(format!("clone socket: {error}")))?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            eof: false,
        })
    }

    /// Wraps an already-connected stream (used by the loopback tests).
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::Io`] when the socket cannot be cloned for the
    /// writer half or the read timeout cannot be applied.
    pub fn from_stream(stream: TcpStream) -> Result<Self, ChatError> {
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)))
            .map_err(|error| ChatError::Io(format!("read timeout: {error}")))?;
        let writer = stream
            .try_clone()
            .map_err(|error| ChatError::Io(format!("clone socket: {error}")))?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            eof: false,
        })
    }
}

impl ChatTransport for TcpTransport {
    fn send_line(&mut self, line: &str) -> Result<(), ChatError> {
        let mut framed = String::with_capacity(line.len() + 2);
        framed.push_str(line);
        framed.push_str("\r\n");
        self.writer
            .write_all(framed.as_bytes())
            .and_then(|()| self.writer.flush())
            .map_err(|error| ChatError::Io(format!("write: {error}")))
    }

    fn read_line(&mut self) -> Result<LineRead, ChatError> {
        if self.eof {
            return Ok(LineRead::Eof);
        }
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => {
                self.eof = true;
                Ok(LineRead::Eof)
            },
            Ok(bytes) => {
                if bytes > MAX_LINE_BYTES {
                    return Err(ChatError::LineTooLong(bytes, MAX_LINE_BYTES));
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    // Empty keep-alive line: report as "no data yet".
                    return Ok(LineRead::WouldBlock);
                }
                Ok(LineRead::Line(trimmed.to_owned()))
            },
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(LineRead::WouldBlock)
            },
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(ChatError::Io(
                format!("invalid UTF-8 on chat socket: {error}"),
            )),
            Err(error) => Err(ChatError::Io(format!("read: {error}"))),
        }
    }

    fn close(&mut self) {
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }
}

/// [`crate::runtime::TransportFactory`] that opens a [`TcpTransport`] per
/// session.
#[derive(Debug, Default, Clone, Copy)]
pub struct TcpTransportFactory;

impl crate::runtime::TransportFactory for TcpTransportFactory {
    fn create(&mut self, config: &ChatConfig) -> Result<Box<dyn ChatTransport>, ChatError> {
        Ok(Box::new(TcpTransport::connect(config)?))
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
    use super::{TcpTransport, TcpTransportFactory};
    use crate::client::ChatClient;
    use crate::config::ChatConfig;
    use crate::runtime::TransportFactory;
    use crate::transport::{ChatTransport, LineRead};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn a_loopback_server_completes_a_full_handshake_and_delivers_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            let mut received = Vec::new();
            // The server stays silent until the client has sent its handshake,
            // then answers with the welcome numeric, a PING and a message.
            for _ in 0..4 {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("read") == 0 {
                    break;
                }
                received.push(line.trim_end().to_owned());
                // IRC framing is CRLF: the raw line on the wire must end in \r\n.
                assert!(line.ends_with("\r\n"), "missing CRLF framing: {line:?}");
            }
            writer
                .write_all(
                    b":tmi.twitch.tv 001 mixerbot :Welcome\r\nPING :loopkeepalive\r\n\
                      @display-name=Alice :alice!alice@a PRIVMSG #mychannel :hello tcp\r\n",
                )
                .expect("write");
            // Read the PONG the client answers the PING with.
            let mut pong = String::new();
            let _ = reader.read_line(&mut pong);
            received.push(pong.trim_end().to_owned());
            received
        });

        let config = ChatConfig::from_pairs([
            ("channel", "mychannel"),
            ("nick", "mixerbot"),
            ("token", "tok"),
            ("host", "127.0.0.1"),
            ("port", &port.to_string()),
        ]);
        let mut client = ChatClient::new(config.clone()).expect("client");
        let mut transport = TcpTransport::connect(&config).expect("connect");
        client.start_handshake(&mut transport).expect("handshake");
        assert!(client.is_connected());
        // Read until the message arrives or the read timeout ticks a few times.
        for _ in 0..50 {
            let keep_running = client.poll_once(&mut transport).expect("poll");
            if client.messages_received() >= 1 {
                break;
            }
            if !keep_running {
                break;
            }
        }
        assert_eq!(
            client.messages_received(),
            1,
            "message was delivered over TCP"
        );
        let events = client.drain_events();
        assert!(events
            .iter()
            .any(|event| matches!(event, crate::ChatEvent::Message(message) if message.text == "hello tcp")));
        transport.close();

        let received = server.join().expect("server thread");
        assert_eq!(received[0], "CAP REQ :twitch.tv/tags twitch.tv/commands");
        assert_eq!(received[1], "PASS oauth:tok");
        assert_eq!(received[2], "NICK mixerbot");
        assert_eq!(received[3], "JOIN #mychannel");
        assert_eq!(received[4], "PONG :loopkeepalive");
    }

    #[test]
    fn connecting_to_a_closed_port_reports_an_io_error() {
        // Bind then drop the listener so the port is (almost certainly) free.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let config = ChatConfig::from_pairs([
            ("channel", "mychannel"),
            ("host", "127.0.0.1"),
            ("port", &port.to_string()),
        ]);
        let error = TcpTransport::connect(&config).expect_err("closed port");
        assert!(error.to_string().contains("connect"), "{error}");
    }

    #[test]
    fn eof_and_would_block_are_reported_over_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            // Wait for the client's CAP line so the write cannot race the close.
            let mut greeting = String::new();
            let _ = reader.read_line(&mut greeting);
            writer.write_all(b"LINE one\r\n").expect("write");
            drop(writer);
            // Dropping the socket makes the client see EOF after the line.
        });
        let config = ChatConfig::from_pairs([
            ("channel", "mychannel"),
            ("host", "127.0.0.1"),
            ("port", &port.to_string()),
        ]);
        let mut transport = TcpTransportFactory.create(&config).expect("factory");
        transport.send_line("CAP REQ :x").expect("send");
        // The first read may return WouldBlock before the server writes.
        let mut line = None;
        for _ in 0..50 {
            match transport.read_line().expect("read") {
                LineRead::Line(value) => {
                    line = Some(value);
                    break;
                },
                LineRead::WouldBlock => {},
                LineRead::Eof => break,
            }
        }
        assert_eq!(line.as_deref(), Some("LINE one"));
        let mut saw_eof = false;
        for _ in 0..50 {
            match transport.read_line().expect("read") {
                LineRead::Eof => {
                    saw_eof = true;
                    break;
                },
                LineRead::WouldBlock => {},
                LineRead::Line(other) => panic!("unexpected line {other:?}"),
            }
        }
        assert!(saw_eof, "closing the peer must surface as Eof");
        // Reading again after EOF keeps reporting EOF.
        assert_eq!(
            transport.read_line().expect("read after eof"),
            LineRead::Eof
        );
        transport.close();
        server.join().expect("server thread");
    }
}
