//! Staff actions that must reach only the selected session.
use super::{Instant, PlayerId, ReliableLane, ReliableMsg, Server};

impl Server {
    pub(super) fn warn_player(
        &mut self,
        player: PlayerId,
        actor: &str,
        reason: &str,
    ) -> (u16, String) {
        if !self.clients.contains_key(&player) {
            return (404, r#"{"ok":false,"error":"player not found"}"#.to_owned());
        }
        // The signed 1.0 client displays server chat even without a chat resource.
        let warning = ReliableMsg::Chat {
            sender_id: PlayerId::SERVER,
            sender_name: "Admin warning".to_owned(),
            message: reason.to_owned(),
        };
        let lane = ReliableLane::for_message(&warning);
        if !self.queue_client_reliable(player, lane, warning, Instant::now()) {
            return (
                503,
                r#"{"ok":false,"error":"could not queue warning"}"#.to_owned(),
            );
        }
        self.note_player(player, "warn", actor, reason, None);
        self.audit_log
            .record(actor, "warn", format!("#{player}"), reason);
        (200, format!(r#"{{"ok":true,"queued":{}}}"#, player.raw()))
    }
}
