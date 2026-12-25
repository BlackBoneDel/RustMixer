//! Field validators shared by the pipe server and the UI handlers.
//!
//! `rm-ipc` deliberately does not depend on `rm-config` (§3.5 keeps the
//! protocol crate free of the persistence layer), so the profile-name rule is
//! repeated here instead of imported; both sides are covered by tests.

/// Longest profile name accepted by the protocol, in characters.
pub const MAX_PROFILE_NAME_LEN: usize = 64;

/// Characters Windows refuses inside a file name.
const FORBIDDEN_PROFILE_NAME_CHARS: [char; 9] = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// Returns `true` when `name` is safe to use as a profile file stem.
///
/// Mirrors `rm_config::validate_profile_name` (1..=64 characters, no control
/// characters, none of `/ \ : * ? " < > |`, no leading/trailing space or dot).
/// `rm-ipc` deliberately does not depend on `rm-config` (§3.5 keeps the
/// protocol crate free of the persistence layer), so the rule is repeated here
/// and both sides are covered by tests.
#[must_use]
pub fn valid_profile_name(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > MAX_PROFILE_NAME_LEN {
        return false;
    }
    if name.chars().any(char::is_control)
        || name
            .chars()
            .any(|c| FORBIDDEN_PROFILE_NAME_CHARS.contains(&c))
    {
        return false;
    }
    !(name.starts_with(' ') || name.starts_with('.') || name.ends_with(' ') || name.ends_with('.'))
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` (§4.1 permits it
// under `#[cfg(test)]`).
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::{valid_profile_name, MAX_PROFILE_NAME_LEN};

    #[test]
    fn profile_names_match_the_rm_config_rules() {
        // Valid names: what `rm_config::validate_profile_name` accepts.
        for name in ["Default", "Streaming", "Gaming 2", "My-Profile_1", "Música"] {
            assert!(valid_profile_name(name), "{name} should be valid");
        }
        // Invalid names: empty, too long, path separators, Windows-reserved
        // characters, control characters, leading/trailing space or dot.
        let too_long = "a".repeat(MAX_PROFILE_NAME_LEN + 1);
        let newline_in_name = ["line", "break"].join("\n");
        let invalid: [&str; 18] = [
            "",
            " ",
            ".",
            "..",
            " leading",
            "trailing ",
            "trailing.",
            "a/b",
            "a\\b",
            "C:name",
            "a*b",
            "a?b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            &newline_in_name,
            &too_long,
        ];
        for name in invalid {
            assert!(!valid_profile_name(name), "{name:?} should be rejected");
        }
        // Exactly at the limit is accepted, one more character is not.
        assert!(valid_profile_name(&"a".repeat(MAX_PROFILE_NAME_LEN)));
        // Multi-byte characters count as one character each, like rm-config.
        assert!(valid_profile_name(&"é".repeat(MAX_PROFILE_NAME_LEN)));
        assert!(!valid_profile_name(&"é".repeat(MAX_PROFILE_NAME_LEN + 1)));
    }

    #[test]
    fn a_dot_inside_the_name_is_allowed() {
        // Only a leading or trailing dot is rejected; a versioned name like
        // "v1.2" is a perfectly valid file stem.
        for name in ["v1.2", "mix.final", "a b.c"] {
            assert!(valid_profile_name(name), "{name} should be valid");
        }
    }
}
