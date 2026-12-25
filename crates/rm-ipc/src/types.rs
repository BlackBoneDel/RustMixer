// crates/rm-ipc/src/types.rs
//
// IPC message types for the named pipe server \\.\pipe\RustMixerControl.
// Compatible with Stream Deck integration (Product 3) and external automation.
// Serialized as JSON (serde_json) over the pipe.

use serde::{Deserialize, Serialize};

/// Command sent by an external client (e.g. future Stream Deck plugin)
/// to the `RustMixerControl` pipe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum IpcCommand {
    /// Set the volume of a specific audio session.
    /// `volume`: 0.0..=1.0 linear.
    SetVolume {
        /// SessionInstanceIdentifier GUID string of the target session.
        session_guid: String,
        /// New linear volume, clamped to 0.0..=1.0 by the server.
        volume: f32,
    },

    /// Mute or unmute a specific audio session.
    MuteSession {
        /// SessionInstanceIdentifier GUID string of the target session.
        session_guid: String,
        /// `true` to mute, `false` to unmute.
        muted: bool,
    },

    /// Set the master volume of a bus.
    SetMasterVol {
        /// `"Monitor"` or `"Stream"`.
        bus: String,
        /// New linear volume, clamped to 0.0..=1.0 by the server.
        volume: f32,
    },

    /// Request a full state snapshot. Server responds with `IpcResponse::StateSnapshot`.
    GetState,

    /// Liveness check.
    Ping,

    /// Product 3 soundboard trigger (used by the Stream Deck plugin and
    /// external automation). `clip` is the clip id (file stem), `bus` is
    /// `"Monitor"` or `"Stream"` and `volume` is linear 0.0..=1.0.
    TriggerSoundboard {
        /// Clip identifier (file stem without extension).
        clip: String,
        /// `"Monitor"` or `"Stream"`.
        bus: String,
        /// Playback volume, clamped to 0.0..=1.0 by the server.
        volume: f32,
    },

    /// Product 3 soundboard stop: silences every active soundboard voice.
    StopSoundboard,

    /// Product 3 exclusive mode (feature `exclusive-mode`): hand the output to
    /// one session (or take it back). `session_guid` is the
    /// `SessionInstanceIdentifier` GUID string of the session that should own
    /// the output; an empty `session_guid` leaves exclusive mode.
    SetExclusiveMode {
        /// Session GUID that should own the output, or `""` to leave.
        session_guid: String,
    },

    /// Product 3 chat (feature `chat`): connect or disconnect the Twitch chat
    /// reader. `channel` is the login name (with or without `#`); an empty
    /// `channel` disconnects. The handler answers `IpcResponse::Error` when the
    /// `chat` feature is not compiled in or the channel is missing.
    SetChatChannel {
        /// Twitch channel login name, or `""` to disconnect.
        channel: String,
    },

    /// Product 3 channel plugin (feature `clap-plugins`): select, bypass or
    /// clear the plugin on one channel. `plugin_id` is the host plugin id
    /// (e.g. `"native:gain-trim"`) and an empty `plugin_id` clears the slot;
    /// `bypassed` toggles the loaded plugin. The handler answers
    /// `IpcResponse::Error` when the `clap-plugins` feature is not compiled
    /// in, the session is unknown or the host rejects the plugin.
    SetChannelPlugin {
        /// SessionInstanceIdentifier GUID string of the target session.
        session_guid: String,
        /// Host plugin id, or `""` to clear the slot.
        plugin_id: String,
        /// `true` to bypass the plugin, `false` to run it.
        bypassed: bool,
    },

    /// Select the output device of one bus (`AppProfile::monitor_device_id`
    /// / `stream_device_id`). `bus` is `"Monitor"` or `"Stream"`; an empty
    /// `device_id` selects the default device (Monitor) or the `"RustMixer
    /// Stream"` virtual device (Stream).
    SetBusDevice {
        /// `"Monitor"` or `"Stream"`.
        bus: String,
        /// Endpoint id, or `""` for the default device.
        device_id: String,
    },

    /// Delete a saved profile file (§0.8). The active profile is refused.
    DeleteProfile {
        /// Profile name (file stem without `.toml`).
        name: String,
    },

    /// Export the active profile to `path` (§0.1): `.json` writes JSON, any
    /// other extension writes TOML.
    ExportProfile {
        /// Destination file path.
        path: String,
    },

    /// Show or hide one channel in the strip row (`ChannelProfile::visible`).
    /// A hidden channel keeps playing and mixing; only its strip is hidden.
    SetChannelVisible {
        /// SessionInstanceIdentifier GUID string of the target session.
        session_guid: String,
        /// `true` to show the channel, `false` to hide its strip.
        visible: bool,
    },
}

/// Response from the `RustMixerControl` pipe server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    /// Command was accepted and applied.
    Ok,

    /// Full state snapshot (JSON-encoded). Response to `GetState`.
    StateSnapshot {
        /// JSON document describing the current mixer state.
        json: String,
    },

    /// Liveness response.
    Pong,

    /// Command failed. Includes a human-readable error message.
    Error {
        /// Description of why the command failed.
        message: String,
    },
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`) and compare floats exactly against
// literal values that round-trip through JSON unmodified.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{IpcCommand, IpcResponse};

    #[test]
    fn commands_round_trip_through_json() {
        let commands = [
            IpcCommand::SetVolume {
                session_guid: "spotify.exe|1234|{guid}".to_owned(),
                volume: 0.42,
            },
            IpcCommand::MuteSession {
                session_guid: "{guid}".to_owned(),
                muted: true,
            },
            IpcCommand::SetMasterVol {
                bus: "Monitor".to_owned(),
                volume: 1.0,
            },
            IpcCommand::GetState,
            IpcCommand::Ping,
            IpcCommand::TriggerSoundboard {
                clip: "airhorn".to_owned(),
                bus: "Stream".to_owned(),
                volume: 0.8,
            },
            IpcCommand::StopSoundboard,
            IpcCommand::SetExclusiveMode {
                session_guid: "{guid}".to_owned(),
            },
            IpcCommand::SetExclusiveMode {
                session_guid: String::new(),
            },
            IpcCommand::SetChatChannel {
                channel: "mixerchannel".to_owned(),
            },
            IpcCommand::SetChatChannel {
                channel: String::new(),
            },
            IpcCommand::SetChannelPlugin {
                session_guid: "{guid}".to_owned(),
                plugin_id: "native:gain-trim".to_owned(),
                bypassed: false,
            },
            IpcCommand::SetChannelPlugin {
                session_guid: "{guid}".to_owned(),
                plugin_id: String::new(),
                bypassed: true,
            },
            IpcCommand::SetChannelVisible {
                session_guid: "{guid}".to_owned(),
                visible: false,
            },
            IpcCommand::SetBusDevice {
                bus: "Monitor".to_owned(),
                device_id: "{0.0.0.00000000}.{speakers}".to_owned(),
            },
            IpcCommand::SetBusDevice {
                bus: "Stream".to_owned(),
                device_id: String::new(),
            },
            IpcCommand::DeleteProfile {
                name: "Old".to_owned(),
            },
            IpcCommand::ExportProfile {
                path: "C:\\Temp\\profile.json".to_owned(),
            },
        ];

        for command in &commands {
            let json = serde_json::to_string(command).expect("serialize command");
            let decoded: IpcCommand = serde_json::from_str(&json).expect("deserialize command");
            assert_eq!(&decoded, command);
        }
    }

    #[test]
    fn command_wire_format_is_tagged_snake_case() {
        let json = serde_json::to_string(&IpcCommand::Ping).expect("serialize ping");
        assert_eq!(json, "{\"command\":\"ping\"}");

        let json = serde_json::to_string(&IpcCommand::SetMasterVol {
            bus: "Stream".to_owned(),
            volume: 0.5,
        })
        .expect("serialize set_master_vol");
        assert_eq!(
            json,
            "{\"command\":\"set_master_vol\",\"bus\":\"Stream\",\"volume\":0.5}"
        );

        let json = serde_json::to_string(&IpcCommand::SetVolume {
            session_guid: "g".to_owned(),
            volume: 0.25,
        })
        .expect("serialize set_volume");
        assert_eq!(
            json,
            "{\"command\":\"set_volume\",\"session_guid\":\"g\",\"volume\":0.25}"
        );
    }

    #[test]
    fn responses_round_trip_through_json() {
        let responses = [
            IpcResponse::Ok,
            IpcResponse::StateSnapshot {
                json: "{\"channels\":[]}".to_owned(),
            },
            IpcResponse::Pong,
            IpcResponse::Error {
                message: "unknown session".to_owned(),
            },
        ];

        for response in &responses {
            let json = serde_json::to_string(response).expect("serialize response");
            let decoded: IpcResponse = serde_json::from_str(&json).expect("deserialize response");
            assert_eq!(&decoded, response);
        }
    }

    #[test]
    fn response_wire_format_is_tagged_snake_case() {
        assert_eq!(
            serde_json::to_string(&IpcResponse::Ok).expect("serialize ok"),
            "{\"status\":\"ok\"}"
        );
        assert_eq!(
            serde_json::to_string(&IpcResponse::StateSnapshot {
                json: "{}".to_owned()
            })
            .expect("serialize snapshot"),
            "{\"status\":\"state_snapshot\",\"json\":\"{}\"}"
        );
    }
    #[test]
    fn device_and_profile_commands_use_the_documented_wire_names() {
        let json = serde_json::to_string(&IpcCommand::SetBusDevice {
            bus: "Monitor".to_owned(),
            device_id: "dev-1".to_owned(),
        })
        .expect("serialize set_bus_device");
        assert_eq!(
            json,
            "{\"command\":\"set_bus_device\",\"bus\":\"Monitor\",\"device_id\":\"dev-1\"}"
        );

        let json = serde_json::to_string(&IpcCommand::DeleteProfile {
            name: "Old".to_owned(),
        })
        .expect("serialize delete_profile");
        assert_eq!(json, "{\"command\":\"delete_profile\",\"name\":\"Old\"}");

        let json = serde_json::to_string(&IpcCommand::ExportProfile {
            path: "C:/out/p.json".to_owned(),
        })
        .expect("serialize export_profile");
        assert_eq!(
            json,
            "{\"command\":\"export_profile\",\"path\":\"C:/out/p.json\"}"
        );

        let json = serde_json::to_string(&IpcCommand::SetChannelVisible {
            session_guid: "{g}".to_owned(),
            visible: false,
        })
        .expect("serialize set_channel_visible");
        assert_eq!(
            json,
            "{\"command\":\"set_channel_visible\",\"session_guid\":\"{g}\",\"visible\":false}"
        );
    }

    #[test]
    fn device_and_profile_commands_round_trip_through_json() {
        for command in [
            IpcCommand::SetBusDevice {
                bus: "Stream".to_owned(),
                device_id: String::new(),
            },
            IpcCommand::DeleteProfile {
                name: "Streaming".to_owned(),
            },
            IpcCommand::ExportProfile {
                path: "D:\\Profiles\\Export.toml".to_owned(),
            },
            IpcCommand::SetChannelVisible {
                session_guid: "obs64.exe|42|{g}".to_owned(),
                visible: true,
            },
        ] {
            let json = serde_json::to_string(&command).expect("serialize");
            let decoded: IpcCommand = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, command);
        }
    }
}
