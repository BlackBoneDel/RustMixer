//! Twitch IRC message parser (pure, no I/O).
//!
//! Twitch chat is IRCv3 over a TLS socket: every line has the shape
//! `[@tags] [:prefix] COMMAND [params...] [:trailing]`. This module turns one
//! raw line into an [`IrcMessage`] and recognises the small set of commands the
//! mixer UI reacts to (`PRIVMSG`, `PING`, `001` welcome, `JOIN`, `ERROR`).
//!
//! Nothing here performs network I/O, so the parser is exercised directly by
//! unit tests even on hosts where the chat transport cannot connect.

use crate::error::ChatError;

/// Maximum length of one incoming IRC line, in bytes.
///
/// Twitch truncates outgoing lines at 500 bytes; incoming lines (with tags) are
/// larger, so the cap is set to 8 KiB and anything beyond it is rejected by the
/// reader instead of being buffered without bound.
pub const MAX_LINE_BYTES: usize = 8 * 1024;

/// Kind of IRC command the mixer cares about.
///
/// Unrecognised verbs are kept as [`IrcCommand::Other`] so the connection can
/// log or ignore them without the parser having to know every extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrcCommand {
    /// `PRIVMSG #channel :text` — one chat message.
    Privmsg {
        /// Channel the message was posted in (including the leading `#`).
        channel: String,
        /// Message text (may be empty for a `/me`-style line).
        text: String,
    },
    /// `PING :payload` — the server wants a matching `PONG`.
    Ping {
        /// Opaque payload to echo back.
        payload: String,
    },
    /// `PONG :payload` — reply to our keep-alive.
    Pong {
        /// Echoed payload.
        payload: String,
    },
    /// `001 <nick> :Welcome ...` — the handshake succeeded.
    Welcome {
        /// Nickname the server assigned us.
        nick: String,
    },
    /// `JOIN #channel` — the server confirmed a channel join.
    Join {
        /// Channel that was joined.
        channel: String,
    },
    /// `ERROR :message` — the server rejected something or is closing.
    Error {
        /// Error text from the server.
        message: String,
    },
    /// Any other command (numerics, `CAP`, `ROOMSTATE`, ...).
    Other {
        /// Uppercased verb (or numeric).
        verb: String,
    },
}

impl IrcCommand {
    /// Returns the IRC verb of this command as an uppercase string.
    #[must_use]
    pub fn verb(&self) -> &str {
        match self {
            Self::Privmsg { .. } => "PRIVMSG",
            Self::Ping { .. } => "PING",
            Self::Pong { .. } => "PONG",
            Self::Welcome { .. } => "001",
            Self::Join { .. } => "JOIN",
            Self::Error { .. } => "ERROR",
            Self::Other { verb } => verb,
        }
    }
}

/// One parsed IRC line: optional tags, optional prefix, command and the raw
/// trailing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrcMessage {
    /// `@key=value;...` tags as `(key, value)` pairs (unescaped).
    pub tags: Vec<(String, String)>,
    /// `:prefix` (the user or server that sent the line, without the `:`).
    pub prefix: Option<String>,
    /// Parsed command with its arguments.
    pub command: IrcCommand,
    /// Text after the final `:` (without the colon), when the line had one.
    pub trailing: Option<String>,
}

impl IrcMessage {
    /// Returns the value of tag `key`, when present.
    #[must_use]
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// Returns the display name of the sender (`display-name` tag, falling
    /// back to the prefix nickname) for a chat message.
    #[must_use]
    pub fn sender_name(&self) -> Option<&str> {
        if let Some(name) = self.tag("display-name") {
            if !name.is_empty() {
                return Some(name);
            }
        }
        self.prefix
            .as_deref()
            .and_then(|prefix| prefix.split('!').next())
            .filter(|nick| !nick.is_empty())
    }
}

/// Parses one raw IRC line (without the trailing CRLF).
///
/// # Errors
///
/// Returns [`ChatError::LineTooLong`] when the line exceeds [`MAX_LINE_BYTES`],
/// and [`ChatError::Handshake`] with a parser reason when the command is
/// missing.
pub fn parse_line(line: &str) -> Result<IrcMessage, ChatError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(ChatError::LineTooLong(line.len(), MAX_LINE_BYTES));
    }
    let mut rest = line.trim_end_matches(['\r', '\n']);

    // Tags: `@a=b;c=d `.
    let mut tags = Vec::new();
    if let Some(after) = rest.strip_prefix('@') {
        let Some((raw_tags, remainder)) = after.split_once(' ') else {
            return Err(ChatError::Handshake(
                "tag section without a command".to_owned(),
            ));
        };
        tags = parse_tags(raw_tags);
        rest = remainder.trim_start();
    }

    // Prefix: `:nick!user@host `.
    let mut prefix = None;
    if let Some(after) = rest.strip_prefix(':') {
        let Some((raw_prefix, remainder)) = after.split_once(' ') else {
            return Err(ChatError::Handshake("prefix without a command".to_owned()));
        };
        prefix = Some(raw_prefix.to_owned());
        rest = remainder.trim_start();
    }

    // The trailing part starts at the first ` :` (or a leading `:`).
    let (head, trailing) = if let Some(after) = rest.strip_prefix(':') {
        ("", Some(after.to_owned()))
    } else if let Some((head, trailing)) = rest.split_once(" :") {
        (head, Some(trailing.to_owned()))
    } else {
        (rest, None)
    };

    let mut parts = head.split_whitespace();
    let Some(verb) = parts.next() else {
        return Err(ChatError::Handshake("empty IRC command".to_owned()));
    };
    let args: Vec<&str> = parts.collect();
    let command = classify(verb, &args, trailing.as_deref());

    Ok(IrcMessage {
        tags,
        prefix,
        command,
        trailing,
    })
}

/// Classifies the verb and arguments into an [`IrcCommand`].
fn classify(verb: &str, args: &[&str], trailing: Option<&str>) -> IrcCommand {
    match verb.to_ascii_uppercase().as_str() {
        "PRIVMSG" => {
            let channel = args.first().copied().unwrap_or_default().to_owned();
            let text = trailing.unwrap_or_default().to_owned();
            IrcCommand::Privmsg { channel, text }
        },
        "PING" => IrcCommand::Ping {
            payload: trailing
                .or_else(|| args.first().copied())
                .unwrap_or_default()
                .to_owned(),
        },
        "PONG" => IrcCommand::Pong {
            payload: trailing
                .or_else(|| args.first().copied())
                .unwrap_or_default()
                .to_owned(),
        },
        "001" => IrcCommand::Welcome {
            nick: args.first().copied().unwrap_or_default().to_owned(),
        },
        "JOIN" => {
            let channel = trailing
                .map(str::to_owned)
                .or_else(|| args.first().map(|c| (*c).to_owned()))
                .unwrap_or_default();
            IrcCommand::Join { channel }
        },
        "ERROR" => IrcCommand::Error {
            message: trailing
                .or_else(|| args.first().copied())
                .unwrap_or_default()
                .to_owned(),
        },
        other => IrcCommand::Other {
            verb: other.to_owned(),
        },
    }
}

/// Parses the `key=value;key2=value2` tag section, unescaping IRCv3 values.
fn parse_tags(raw: &str) -> Vec<(String, String)> {
    raw.split(';')
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once('=') {
            Some((key, value)) => (key.to_owned(), unescape_tag(value)),
            None => (entry.to_owned(), String::new()),
        })
        .collect()
}

/// Unescapes the IRCv3 tag escapes (`\s`, `\:`, `\\`, `\r`, `\n`).
fn unescape_tag(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some(':') => out.push(';'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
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
    use super::{parse_line, IrcCommand, IrcMessage, MAX_LINE_BYTES};

    #[test]
    fn a_privmsg_with_tags_is_parsed() {
        let line = "@badge-info=;badges=;color=#FF0000;display-name=Alice;emotes=;mod=0 \
                    :alice!alice@alice.tmi.twitch.tv PRIVMSG #mychannel :hello world";
        let message = parse_line(line).expect("parse");
        assert_eq!(
            message.command,
            IrcCommand::Privmsg {
                channel: "#mychannel".to_owned(),
                text: "hello world".to_owned(),
            }
        );
        assert_eq!(message.tag("display-name"), Some("Alice"));
        assert_eq!(message.tag("color"), Some("#FF0000"));
        assert_eq!(message.tag("missing"), None);
        assert_eq!(message.sender_name(), Some("Alice"));
        assert_eq!(
            message.prefix.as_deref(),
            Some("alice!alice@alice.tmi.twitch.tv")
        );
        assert_eq!(message.trailing.as_deref(), Some("hello world"));
        assert_eq!(message.command.verb(), "PRIVMSG");
    }

    #[test]
    fn tag_escapes_are_unescaped() {
        let message = parse_line(
            "@display-name=Bob\\sThe\\sBuilder;system-msg=a\\:b\\\\c\\r\\n;flag :bob!bob@b PRIVMSG #c :hi",
        )
        .expect("parse");
        assert_eq!(message.tag("display-name"), Some("Bob The Builder"));
        assert_eq!(message.tag("system-msg"), Some("a;b\\c\r\n"));
        assert_eq!(message.tag("flag"), Some(""));
        assert_eq!(message.sender_name(), Some("Bob The Builder"));
    }

    #[test]
    fn sender_name_is_none_without_a_nickname() {
        let message = parse_line("@display-name= :!@ PRIVMSG #room :yo").expect("parse");
        // Empty display name, prefix nick is empty: no sender is invented.
        assert_eq!(message.sender_name(), None);
        // A parsed prefix always yields the part before '!' as the name.
        let message = parse_line(":hostonly PRIVMSG #room :yo").expect("parse");
        assert_eq!(message.sender_name(), Some("hostonly"));
    }

    #[test]
    fn sender_name_falls_back_to_the_prefix_nick() {
        let message =
            parse_line(":carol!carol@carol.tmi.twitch.tv PRIVMSG #room :yo").expect("parse");
        assert_eq!(message.sender_name(), Some("carol"));
        // An empty display-name tag is ignored in favour of the nick.
        let message =
            parse_line("@display-name= :carol!carol@carol.tmi.twitch.tv PRIVMSG #room :yo")
                .expect("parse");
        assert_eq!(message.sender_name(), Some("carol"));
    }

    #[test]
    fn ping_welcome_join_error_and_other_are_classified() {
        assert_eq!(
            parse_line("PING :tmi.twitch.tv").expect("ping").command,
            IrcCommand::Ping {
                payload: "tmi.twitch.tv".to_owned()
            }
        );
        assert_eq!(
            parse_line("PING tmi.twitch.tv").expect("ping bare").command,
            IrcCommand::Ping {
                payload: "tmi.twitch.tv".to_owned()
            }
        );
        assert_eq!(
            parse_line(":tmi.twitch.tv PONG tmi.twitch.tv :bot")
                .expect("pong")
                .command,
            IrcCommand::Pong {
                payload: "bot".to_owned()
            }
        );
        assert_eq!(
            parse_line(":tmi.twitch.tv 001 mixerbot :Welcome, GLHF!")
                .expect("welcome")
                .command,
            IrcCommand::Welcome {
                nick: "mixerbot".to_owned()
            }
        );
        assert_eq!(
            parse_line(":mixerbot!mixerbot@mixerbot.tmi.twitch.tv JOIN #mychannel")
                .expect("join")
                .command,
            IrcCommand::Join {
                channel: "#mychannel".to_owned()
            }
        );
        assert_eq!(
            parse_line(":mixerbot!mixerbot@mixerbot.tmi.twitch.tv JOIN :#mychannel")
                .expect("join trailing")
                .command,
            IrcCommand::Join {
                channel: "#mychannel".to_owned()
            }
        );
        assert_eq!(
            parse_line("ERROR :Login authentication failed")
                .expect("error")
                .command,
            IrcCommand::Error {
                message: "Login authentication failed".to_owned()
            }
        );
        let other = parse_line("@emote-only=0 :tmi.twitch.tv ROOMSTATE #mychannel").expect("other");
        assert_eq!(
            other.command,
            IrcCommand::Other {
                verb: "ROOMSTATE".to_owned()
            }
        );
        assert_eq!(other.command.verb(), "ROOMSTATE");
    }

    #[test]
    fn malformed_and_oversized_lines_are_rejected() {
        assert!(parse_line("").is_err());
        assert!(parse_line("@only-tags").is_err());
        assert!(parse_line(":prefix-without-command").is_err());
        let long = format!("PRIVMSG #c :{}", "x".repeat(MAX_LINE_BYTES + 1));
        let error = parse_line(&long).expect_err("too long");
        assert!(error.to_string().contains("too long"), "{error}");
        // The documented cap is 8 KiB: a 9 KiB line is rejected even without
        // consulting the constant (guards the constant's value itself).
        let nine_kib = format!("PRIVMSG #c :{}", "x".repeat(9 * 1024));
        assert!(
            parse_line(&nine_kib).is_err(),
            "a 9 KiB line must exceed the 8 KiB cap"
        );
        assert_eq!(MAX_LINE_BYTES, 8 * 1024);
        // A line at the exact limit is still accepted.
        let prefix = "PRIVMSG #c :";
        let filler = "x".repeat(MAX_LINE_BYTES - prefix.len());
        let message: IrcMessage = parse_line(&format!("{prefix}{filler}")).expect("at limit");
        assert_eq!(message.tag("anything"), None);
    }

    #[test]
    fn trailing_colon_inside_text_is_preserved() {
        let message = parse_line(":a!a@a PRIVMSG #c :time is 12:30:45, see :)").expect("parse");
        assert_eq!(
            message.command,
            IrcCommand::Privmsg {
                channel: "#c".to_owned(),
                text: "time is 12:30:45, see :)".to_owned(),
            }
        );
        // A colon inside the head (not preceded by a space) must stay part of
        // the head, so a message whose text starts with a colon keeps it.
        let colon_text = parse_line(":a!a@a PRIVMSG #c ::leading colon").expect("parse");
        assert_eq!(
            colon_text.command,
            IrcCommand::Privmsg {
                channel: "#c".to_owned(),
                text: ":leading colon".to_owned(),
            }
        );
        // A PRIVMSG without a trailing section has empty text.
        let empty = parse_line(":a!a@a PRIVMSG #c").expect("parse");
        assert_eq!(
            empty.command,
            IrcCommand::Privmsg {
                channel: "#c".to_owned(),
                text: String::new(),
            }
        );
    }
}
