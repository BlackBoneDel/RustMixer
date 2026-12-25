//! Chat connection settings and validation.
//!
//! The chat feature is strictly opt-in (§8.1: the default build is 100%
//! offline). [`ChatConfig`] holds everything needed to open the Twitch IRC
//! connection and never touches `rm-audio` or `rm-config`; the UI builds the
//! config from the profile and the optional environment variables and hands it
//! to [`crate::ChatClient`].
//!
//! Secrets (the OAuth token) are never logged: the `Debug` implementation
//! redacts it, and `validate` only reports its length.

use crate::error::ChatError;

/// Default Twitch IRC host.
pub const DEFAULT_HOST: &str = "irc.chat.twitch.tv";

/// Default Twitch IRC TLS port.
pub const DEFAULT_PORT: u16 = 6697;

/// Default IRC nickname used when the config does not provide one.
pub const DEFAULT_NICK: &str = "justinfan0000";

/// Default IRC client capabilities requested at connect time.
pub const DEFAULT_CAPS: &str = "twitch.tv/tags twitch.tv/commands";

/// Maximum accepted OAuth token length (Twitch tokens are ~30–64 chars; the
/// generous cap still rejects a multi-kilobyte paste by mistake).
pub const MAX_TOKEN_LEN: usize = 256;

/// Maximum accepted channel name length.
pub const MAX_CHANNEL_LEN: usize = 64;

/// Maximum accepted nickname length.
pub const MAX_NICK_LEN: usize = 64;

/// Everything needed to open the Twitch IRC connection.
#[derive(Clone, PartialEq, Eq)]
pub struct ChatConfig {
    /// IRC host (`irc.chat.twitch.tv` by default).
    pub host: String,
    /// IRC TLS port (`6697` by default).
    pub port: u16,
    /// Nickname to authenticate as. Anonymous reads use `justinfanNNNN`.
    pub nick: String,
    /// OAuth token (`oauth:xxxx` or the raw token). Empty for anonymous reads.
    pub token: String,
    /// Channels to join, with or without a leading `#`.
    pub channels: Vec<String>,
    /// Whether the connection also sends chat messages (requires a real token).
    pub send_enabled: bool,
}

impl std::fmt::Debug for ChatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("nick", &self.nick)
            .field("token_len", &self.token.len())
            .field("channels", &self.channels)
            .field("send_enabled", &self.send_enabled)
            .finish()
    }
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            nick: DEFAULT_NICK.to_owned(),
            token: String::new(),
            channels: Vec::new(),
            send_enabled: false,
        }
    }
}

impl ChatConfig {
    /// Builds a config from a profile-independent key/value source (the UI
    /// passes the environment and the profile's chat section).
    ///
    /// Recognised keys:
    /// * `channel` (also `channels`, comma separated) — channels to join,
    ///   with or without `#`.
    /// * `nick` — the IRC nickname.
    /// * `token` — the OAuth token.
    /// * `host` / `port` — connection endpoint overrides (tests, proxies).
    /// * `send` (`"1"` / `"true"` / `"yes"`) — enable sending chat messages.
    #[must_use]
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut config = Self::default();
        for (key, value) in pairs {
            match key {
                "channel" => config.channels.extend(split_channels(value)),
                "channels" => config.channels.extend(split_channels(value)),
                "nick" if !value.is_empty() => config.nick = value.to_owned(),
                "token" if !value.is_empty() => config.token = value.to_owned(),
                "host" if !value.is_empty() => config.host = value.to_owned(),
                "port" => {
                    if let Ok(port) = value.parse::<u16>() {
                        if port > 0 {
                            config.port = port;
                        }
                    }
                },
                "send" => {
                    config.send_enabled = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    );
                },
                _ => {},
            }
        }
        config.channels = normalize_channels(&config.channels);
        config
    }

    /// Returns `true` when the config reads chat anonymously (no token).
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        self.token.is_empty()
    }

    /// Returns the IRC `PASS` value, prefixed with `oauth:` exactly once.
    #[must_use]
    pub fn pass_command_value(&self) -> String {
        if self.token.starts_with("oauth:") {
            self.token.clone()
        } else {
            format!("oauth:{}", self.token)
        }
    }

    /// Returns the channel list with a leading `#` on every entry.
    #[must_use]
    pub fn irc_channels(&self) -> Vec<String> {
        normalize_channels(&self.channels)
    }

    /// Validates the configuration before a connection is attempted.
    ///
    /// # Errors
    ///
    /// Returns [`ChatError::InvalidConfig`] describing the first problem:
    /// missing host, zero port, empty or overlong nick, overlong token, a
    /// missing channel, invalid channel characters, or `send_enabled` with an
    /// anonymous token (`justinfan*` cannot post).
    pub fn validate(&self) -> Result<(), ChatError> {
        if self.host.trim().is_empty() {
            return Err(ChatError::InvalidConfig(
                "host must not be empty".to_owned(),
            ));
        }
        if self.port == 0 {
            return Err(ChatError::InvalidConfig("port must not be zero".to_owned()));
        }
        let nick = self.nick.trim();
        if nick.is_empty() || nick.len() > MAX_NICK_LEN {
            return Err(ChatError::InvalidConfig(format!(
                "nick must be 1..={MAX_NICK_LEN} characters"
            )));
        }
        if nick.chars().any(char::is_whitespace) {
            return Err(ChatError::InvalidConfig(
                "nick must not contain spaces".to_owned(),
            ));
        }
        if self.token.len() > MAX_TOKEN_LEN {
            return Err(ChatError::InvalidConfig(format!(
                "token is too long ({} bytes, maximum {MAX_TOKEN_LEN})",
                self.token.len()
            )));
        }
        if self.token.chars().any(char::is_whitespace) {
            return Err(ChatError::InvalidConfig(
                "token must not contain whitespace".to_owned(),
            ));
        }
        let channels = self.irc_channels();
        if channels.is_empty() {
            return Err(ChatError::InvalidConfig(
                "at least one channel is required".to_owned(),
            ));
        }
        for channel in &channels {
            validate_channel(channel)?;
        }
        if self.send_enabled && self.is_anonymous() {
            return Err(ChatError::InvalidConfig(
                "sending requires an OAuth token (anonymous reads cannot post)".to_owned(),
            ));
        }
        Ok(())
    }

    /// Returns the channels that should be joined, with `#` prefixes.
    #[must_use]
    pub fn normalized_channels(&self) -> Vec<String> {
        normalize_channels(&self.channels)
    }
}

/// Validates one normalized channel (`#name`).
fn validate_channel(channel: &str) -> Result<(), ChatError> {
    let Some(name) = channel.strip_prefix('#') else {
        return Err(ChatError::InvalidConfig(format!(
            "channel {channel:?} must start with '#'"
        )));
    };
    if name.is_empty() || name.len() > MAX_CHANNEL_LEN {
        return Err(ChatError::InvalidConfig(format!(
            "channel name must be 1..={MAX_CHANNEL_LEN} characters"
        )));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(ChatError::InvalidConfig(format!(
            "channel {channel:?} contains invalid characters"
        )));
    }
    Ok(())
}

/// Splits a comma separated channel list.
fn split_channels(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Normalizes a channel list: trims, lowercases, prefixes `#`, drops
/// duplicates while keeping the first occurrence order.
fn normalize_channels(channels: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in channels {
        let trimmed = raw.trim().trim_start_matches('#');
        if trimmed.is_empty() {
            continue;
        }
        let normalized = format!("#{}", trimmed.to_ascii_lowercase());
        if !out.iter().any(|existing| existing == &normalized) {
            out.push(normalized);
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
    use super::{ChatConfig, DEFAULT_HOST, DEFAULT_NICK, DEFAULT_PORT, MAX_TOKEN_LEN};

    #[test]
    fn defaults_are_the_twitch_tls_irc_endpoint() {
        let config = ChatConfig::default();
        assert_eq!(config.host, DEFAULT_HOST);
        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.nick, DEFAULT_NICK);
        assert!(config.token.is_empty());
        assert!(config.is_anonymous());
        assert!(config.channels.is_empty());
        assert!(!config.send_enabled);
        // The default is invalid only because no channel is configured.
        let error = config.validate().expect_err("no channel");
        assert!(error.to_string().contains("channel"), "{error}");
        // The token is redacted from Debug output.
        let rendered = format!("{config:?}");
        assert!(rendered.contains("token_len"), "{rendered}");
    }

    #[test]
    fn from_pairs_reads_channels_nick_token_host_and_port() {
        let config = ChatConfig::from_pairs([
            ("channel", "MyChannel, other"),
            ("channel", "other"),
            ("channels", "#third"),
            ("nick", "mixerbot"),
            ("token", "abc123"),
            ("host", "localhost"),
            ("port", "6667"),
            ("send", "true"),
            ("unknown", "ignored"),
        ]);
        assert_eq!(config.host, "localhost");
        assert_eq!(config.port, 6667);
        assert_eq!(config.nick, "mixerbot");
        assert_eq!(config.token, "abc123");
        // Duplicates collapse and every channel gets a leading '#'.
        assert_eq!(
            config.channels,
            vec![
                "#mychannel".to_owned(),
                "#other".to_owned(),
                "#third".to_owned()
            ]
        );
        assert!(config.send_enabled);
        assert!(!config.is_anonymous());
        assert_eq!(config.pass_command_value(), "oauth:abc123");
        config.validate().expect("valid config");

        // A port of 0 or garbage leaves the default in place.
        let config = ChatConfig::from_pairs([("port", "0"), ("port", "nope")]);
        assert_eq!(config.port, DEFAULT_PORT);
    }

    #[test]
    fn oauth_prefix_is_not_doubled() {
        let config = ChatConfig::from_pairs([("token", "oauth:abcdef"), ("channel", "c")]);
        assert_eq!(config.pass_command_value(), "oauth:abcdef");
        let config = ChatConfig::from_pairs([("token", "plain"), ("channel", "c")]);
        assert_eq!(config.pass_command_value(), "oauth:plain");
    }

    #[test]
    fn validation_rejects_bad_fields() {
        let base = || ChatConfig::from_pairs([("channel", "mychannel")]);
        base().validate().expect("baseline valid");

        let mut config = base();
        config.host = "  ".to_owned();
        assert!(config
            .validate()
            .expect_err("host")
            .to_string()
            .contains("host"));

        let mut config = base();
        config.port = 0;
        assert!(config
            .validate()
            .expect_err("port")
            .to_string()
            .contains("port"));

        let mut config = base();
        config.nick = String::new();
        assert!(config
            .validate()
            .expect_err("nick")
            .to_string()
            .contains("nick"));

        let mut config = base();
        config.nick = "bad nick".to_owned();
        assert!(config
            .validate()
            .expect_err("nick space")
            .to_string()
            .contains("nick"));

        let mut config = base();
        config.token = "x".repeat(MAX_TOKEN_LEN + 1);
        assert!(config
            .validate()
            .expect_err("token")
            .to_string()
            .contains("token"));

        let mut config = base();
        config.token = "bad token".to_owned();
        assert!(config
            .validate()
            .expect_err("token space")
            .to_string()
            .contains("token"));

        let mut config = base();
        config.channels = vec!["#bad channel".to_owned()];
        assert!(config
            .validate()
            .expect_err("channel chars")
            .to_string()
            .contains("channel"));

        let mut config = base();
        config.channels = vec!["#".to_owned()];
        // Normalization drops the bare '#', leaving no channels.
        assert!(config
            .validate()
            .expect_err("empty channel")
            .to_string()
            .contains("channel"));

        let mut config = base();
        config.send_enabled = true;
        assert!(config
            .validate()
            .expect_err("anonymous send")
            .to_string()
            .contains("OAuth"));
        config.token = "tok".to_owned();
        config.validate().expect("send with token is valid");
    }

    #[test]
    fn irc_channels_and_normalized_channels_agree() {
        let mut config = ChatConfig::default();
        config.channels = vec!["  #A  ".to_owned(), "b".to_owned(), "".to_owned()];
        assert_eq!(
            config.irc_channels(),
            vec!["#a".to_owned(), "#b".to_owned()]
        );
        assert_eq!(config.irc_channels(), config.normalized_channels());
    }
}
