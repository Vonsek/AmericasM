//! Rules for script-requested screenshots (P7, `screenshot-basic` compatible).
//!
//! Only the game frame is captured (never the desktop). A server can capture a player only when
//! `[screenshots] allow = true`, the caller is allowed by ACE, and uploads go to an address the
//! server config names. The join text tells players. The capture itself happens in the client.

/// Largest upload accepted by the server (bytes).
pub const MAX_SCREENSHOT_BYTES: usize = 4 * 1024 * 1024;
/// A player's screenshot can be requested at most this often.
pub const MIN_SECONDS_BETWEEN_CAPTURES: u64 = 5;
pub const SCREENSHOT_ERROR_CODE: &str = "AM-403";
/// Shown to players when the server allows screenshots.
pub const JOIN_NOTICE: &str =
    "This server can take screenshots of your game window (never your desktop) for moderation.";

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Disabled,
    NotAllowed,
    TooSoon,
    BadUploadAddress,
}

/// Decides whether a request may go to the player.
pub fn authorize(
    server_allows: bool,
    caller_has_ace: bool,
    seconds_since_last: Option<u64>,
) -> Result<(), Refusal> {
    if !server_allows {
        return Err(Refusal::Disabled);
    }
    if !caller_has_ace {
        return Err(Refusal::NotAllowed);
    }
    if seconds_since_last.is_some_and(|s| s < MIN_SECONDS_BETWEEN_CAPTURES) {
        return Err(Refusal::TooSoon);
    }
    Ok(())
}

/// An upload target must be an `https://` address whose host is in the server's allow list
/// (exact host match, no credentials in the URL).
pub fn upload_url_allowed(url: &str, allowed_hosts: &[String]) -> Result<(), Refusal> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(Refusal::BadUploadAddress);
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(Refusal::BadUploadAddress);
    }
    let host = authority.rsplit_once(':').map_or(authority, |(h, p)| {
        if p.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            authority
        }
    });
    if allowed_hosts.iter().any(|a| a.eq_ignore_ascii_case(host)) {
        Ok(())
    } else {
        Err(Refusal::BadUploadAddress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_server_switch_ace_and_spacing() {
        assert_eq!(authorize(false, true, None), Err(Refusal::Disabled));
        assert_eq!(authorize(true, false, None), Err(Refusal::NotAllowed));
        assert_eq!(authorize(true, true, Some(1)), Err(Refusal::TooSoon));
        assert!(authorize(true, true, Some(60)).is_ok());
        assert!(authorize(true, true, None).is_ok());
    }

    #[test]
    fn upload_host_must_be_listed_and_https_without_credentials() {
        let hosts = vec!["files.example.com".to_owned()];
        assert!(upload_url_allowed("https://files.example.com/up", &hosts).is_ok());
        assert!(upload_url_allowed("https://FILES.example.com:8443/up", &hosts).is_ok());
        assert!(upload_url_allowed("http://files.example.com/up", &hosts).is_err());
        assert!(upload_url_allowed("https://evil.com/up", &hosts).is_err());
        assert!(upload_url_allowed("https://files.example.com@evil.com/up", &hosts).is_err());
        assert!(upload_url_allowed("https://files.example.com.evil.com/", &hosts).is_err());
    }
}
