//! Update check against the latest GitHub release (Settings → "Update").
//!
//! RustMixer ships as an MSI / portable zip from GitHub Releases, so the
//! check asks the GitHub API for the newest release tag and compares it with
//! the running version. The network call runs on a background thread (`curl.exe`
//! ships with Windows 10 1803+ and Windows 11, so no HTTP dependency is
//! added); the UI thread only receives the result through a channel.
//!
//! Installing stays a one-click step in Windows: when a newer release exists
//! the Update button opens its release page in the browser, where the MSI is
//! one click away (an .msi install needs the UAC prompt anyway, which a
//! silent self-installer must not bypass).

/// GitHub repository the releases are published from.
const REPO: &str = "BlackBoneDel/RustMixer";

/// A newer release discovered by [`check_for_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Release tag as published (e.g. `"v0.3.1"`).
    pub version: String,
    /// Browser URL of the release page.
    pub url: String,
}

/// Extracts `tag_name` from a GitHub latest-release API response body.
#[must_use]
pub fn parse_latest_tag(response_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(response_json).ok()?;
    value.get("tag_name")?.as_str().map(ToOwned::to_owned)
}

/// Numeric dotted-version comparison: `true` when `latest` is strictly newer
/// than `current` (leading `v` ignored, missing components count as 0,
/// non-numeric components count as 0).
#[must_use]
pub fn is_newer_version(latest: &str, current: &str) -> bool {
    fn parts(version: &str) -> Vec<u32> {
        version
            .trim()
            .trim_start_matches('v')
            .split('.')
            .map(|part| part.trim().parse::<u32>().unwrap_or(0))
            .collect()
    }
    let latest_parts = parts(latest);
    let current_parts = parts(current);
    let len = latest_parts.len().min(current_parts.len());
    for index in 0..len {
        let (left, right) = (latest_parts[index], current_parts[index]);
        if left != right {
            return left > right;
        }
    }
    latest_parts.len() > current_parts.len() && latest_parts[len..].iter().any(|part| *part > 0)
}

/// Queries GitHub for the latest release and compares it with `current`.
///
/// Returns `Ok(Some(info))` when a newer release exists, `Ok(None)` when the
/// running version is current, and `Err` when the check could not run
/// (offline, `curl.exe` missing, unexpected response).
///
/// # Errors
///
/// Returns `Err` with a human-readable message on any network or parse
/// failure; on non-Windows hosts it always returns `Err` because the shipped
/// `curl.exe` is only available there.
pub fn check_for_update(current: &str) -> Result<Option<UpdateInfo>, String> {
    let tag = fetch_latest_tag()?;
    if is_newer_version(&tag, current) {
        Ok(Some(UpdateInfo {
            url: format!("https://github.com/{REPO}/releases/tag/{tag}"),
            version: tag,
        }))
    } else {
        Ok(None)
    }
}

/// Opens the release page of `url` in the default browser.
///
/// # Errors
///
/// Returns `Err` when the browser cannot be launched (non-Windows hosts).
pub fn open_release_page(url: &str) -> Result<(), String> {
    platform_open_url(url)
}

/// Windows implementation of the GitHub API query via the system `curl.exe`.
#[cfg(windows)]
fn fetch_latest_tag() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: never flash a console from a GUI-subsystem process.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("curl.exe")
        .args([
            "-fsSL",
            "--max-time",
            "10",
            "-H",
            "User-Agent: RustMixer",
            &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| format!("no se pudo lanzar curl.exe: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "curl.exe terminó con código {}",
            output.status.code().unwrap_or(-1)
        ));
    }
    let body = String::from_utf8_lossy(&output.stdout);
    parse_latest_tag(&body).ok_or_else(|| "respuesta inesperada de GitHub".to_owned())
}

/// Windows implementation of opening a URL through the shell `start` verb.
#[cfg(windows)]
fn platform_open_url(url: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("no se pudo abrir el navegador: {error}"))?;
    Ok(())
}

/// Non-Windows fallback: updates ship only as Windows installers.
#[cfg(not(windows))]
fn fetch_latest_tag() -> Result<String, String> {
    Err("la búsqueda de actualizaciones solo está disponible en Windows".to_owned())
}

/// Non-Windows fallback: updates ship only as Windows installers.
#[cfg(not(windows))]
fn platform_open_url(_url: &str) -> Result<(), String> {
    Err("la búsqueda de actualizaciones solo está disponible en Windows".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_tag_is_extracted_from_the_api_response() {
        let body = r#"{"tag_name":"v0.3.1","name":"RustMixer v0.3.1"}"#;
        assert_eq!(parse_latest_tag(body).as_deref(), Some("v0.3.1"));
        assert_eq!(parse_latest_tag("{}"), None);
        assert_eq!(parse_latest_tag("not json"), None);
    }

    #[test]
    fn newer_versions_compare_numerically() {
        assert!(is_newer_version("v0.3.1", "0.3.0"));
        assert!(is_newer_version("0.4.0", "0.3.9"));
        assert!(is_newer_version("v1", "0.9.9"));
        assert!(!is_newer_version("v0.3.0", "0.3.0"));
        assert!(!is_newer_version("v0.2.9", "0.3.0"));
        assert!(!is_newer_version("v0.3.0", "v0.3.0"));
    }

    #[cfg(not(windows))]
    #[test]
    fn update_check_is_unavailable_off_windows() {
        assert!(check_for_update("0.3.1").is_err());
        assert!(open_release_page("https://example.com").is_err());
    }
}
