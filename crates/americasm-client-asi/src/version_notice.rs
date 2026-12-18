//! Version notices shown once the player is in the world: the client is behind the server (#291)
//! or runs an experimental build (#293).
//!
//! A notice waits while the character creator is open (a new player lands there first and would
//! miss it), then goes out once as an Important warning that also lands in the inbox.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use americasm_proto::BuildInfo;

const NOTICE_MS: u32 = 15_000;

/// Servers (endpoint, server release) already warned about in this game launch.
static WARNED_SERVERS: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);
/// The experimental-build notice is shown once per game launch.
static PRERELEASE_SHOWN: AtomicBool = AtomicBool::new(false);
/// Notices waiting for the character creator to close.
static PENDING: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

fn local_build() -> &'static BuildInfo {
    static LOCAL: std::sync::OnceLock<BuildInfo> = std::sync::OnceLock::new();
    LOCAL.get_or_init(BuildInfo::local)
}

/// Mismatch text for `server` at `endpoint`, once per (endpoint, server release) in `warned`.
pub fn mismatch_once(
    warned: &mut HashSet<(String, String)>,
    endpoint: &str,
    local: &BuildInfo,
    server: Option<&BuildInfo>,
) -> Option<String> {
    let server = server?;
    // Runs every poll: the already-warned check comes before any allocation.
    if warned
        .iter()
        .any(|(ep, release)| ep == endpoint && *release == server.release)
    {
        return None;
    }
    warned.insert((endpoint.to_owned(), server.release.clone()));
    americasm_proto::version_mismatch_warning(local, Some(server))
}

/// Experimental-build text for the client's own `version`, with the way back to stable builds.
pub fn prerelease_text(version: &str) -> Option<String> {
    americasm_proto::prerelease_warning(version).map(|w| {
        format!("{w} To go back to stable builds, turn off \"Experimental builds\" in the launcher.")
    })
}

/// Called every transport poll. `in_world` is true once the player entered the world on a
/// connected session.
pub fn tick(in_world: bool, endpoint: &str, server: Option<&BuildInfo>) {
    if in_world {
        queue_for(endpoint, server);
    }
    flush();
}

fn queue_for(endpoint: &str, server: Option<&BuildInfo>) {
    let mut found: Vec<(&'static str, String)> = Vec::new();
    if !PRERELEASE_SHOWN.swap(true, Ordering::AcqRel)
        && let Some(text) = prerelease_text(env!("CARGO_PKG_VERSION"))
    {
        found.push(("Experimental build", text));
    }
    if let Some(server) = server
        && let Ok(mut warned) = WARNED_SERVERS.lock()
        && let Some(text) = mismatch_once(
            warned.get_or_insert_with(HashSet::new),
            endpoint,
            local_build(),
            Some(server),
        )
    {
        found.push(("Version mismatch", text));
    }
    if found.is_empty() {
        return;
    }
    if let Ok(mut pending) = PENDING.lock() {
        pending.extend(found);
    }
}

fn flush() {
    if crate::overlay_d3d12::is_creator_open() {
        return;
    }
    let ready: Vec<(&'static str, String)> = match PENDING.lock() {
        Ok(mut pending) if !pending.is_empty() => std::mem::take(&mut *pending),
        _ => return,
    };
    for (title, text) in ready {
        crate::diag_log::log("version_notice", &format!("{title}: {text}"));
        crate::native_notify::show_notice(americasm_scripting::HudNotice::new(
            title,
            &text,
            americasm_scripting::NoticeKind::Warning,
            NOTICE_MS,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_warned_about_once_per_release() {
        let mut warned = HashSet::new();
        let mut local = BuildInfo::local();
        local.release = "3.6.0".to_owned();
        let mut server = BuildInfo::local();
        server.release = "3.6.2".to_owned();
        let ep = "1.2.3.4:30120";
        assert!(mismatch_once(&mut warned, ep, &local, Some(&server)).is_some());
        assert!(mismatch_once(&mut warned, ep, &local, Some(&server)).is_none());
        // Another server, or the same server after an update, warns again.
        assert!(mismatch_once(&mut warned, "5.6.7.8:30120", &local, Some(&server)).is_some());
        server.release = "3.6.3".to_owned();
        assert!(mismatch_once(&mut warned, ep, &local, Some(&server)).is_some());
        // Same release, or no descriptor: nothing.
        assert!(mismatch_once(&mut warned, ep, &server, Some(&server)).is_none());
        assert!(mismatch_once(&mut warned, ep, &local, None).is_none());
    }

    #[test]
    fn experimental_clients_are_told_how_to_go_back() {
        let t = prerelease_text("3.6.1-exp.42").unwrap();
        assert!(t.contains("3.6.1-exp.42") && t.contains("Experimental builds"));
        assert!(prerelease_text("3.6.2").is_none());
    }
}
