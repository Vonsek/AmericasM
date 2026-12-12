//! Bounded local staff history. The SQLite writer stores one slot per event.
//! Serial numbers preserve ordering across restarts even within one second.
use super::{BanList, PlayerId, Server, escape_json_str};
use rusqlite::{Connection, Transaction};
use std::collections::VecDeque;
use std::time::Duration;

const CAPACITY: usize = 256;

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    serial: i64,
    created: u64,
    identity: String,
    nickname: String,
    event: String,
    actor: String,
    reason: String,
    duration: Option<u64>,
}

impl Entry {
    pub(crate) fn slot(&self) -> i64 {
        self.serial.rem_euclid(CAPACITY as i64)
    }

    fn json(&self) -> String {
        format!(
            r#"{{"serial":{},"created_unix_secs":{},"identity_id":"{}","nickname":"{}","event_type":"{}","actor":"{}","reason":"{}","duration_secs":{}}}"#,
            self.serial,
            self.created,
            escape_json_str(&self.identity),
            escape_json_str(&self.nickname),
            escape_json_str(&self.event),
            escape_json_str(&self.actor),
            escape_json_str(&self.reason),
            self.duration
                .map_or_else(|| "null".to_owned(), |d| d.to_string())
        )
    }

    pub(crate) fn save(&self, tx: &Transaction<'_>) -> Result<(), String> {
        tx.execute(
            "INSERT OR REPLACE INTO server_meta(key,value) VALUES (?1,?2)",
            (format!("staff.history.{}", self.slot()), self.json()),
        )
        .map(|_| ())
        .map_err(|e| format!("persist staff history: {e}"))
    }
}

#[derive(Default, Debug)]
pub(crate) struct History(VecDeque<Entry>);

impl History {
    pub(crate) fn load(conn: &Connection) -> rusqlite::Result<Self> {
        let mut stmt = conn.prepare(
            "SELECT value->>'serial',value->>'created_unix_secs',value->>'identity_id',
                    value->>'nickname',value->>'event_type',value->>'actor',value->>'reason',
                    value->>'duration_secs'
             FROM server_meta WHERE key GLOB 'staff.history.*' AND json_valid(value)
             ORDER BY 1 DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([CAPACITY], |r| {
            Ok(Entry {
                serial: r.get(0)?,
                created: r.get(1)?,
                identity: r.get(2)?,
                nickname: r.get(3)?,
                event: r.get(4)?,
                actor: r.get(5)?,
                reason: r.get(6)?,
                duration: r.get(7)?,
            })
        })?;
        let mut entries = VecDeque::new();
        for row in rows {
            match row {
                Ok(e) if e.serial > 0 && e.serial < i64::MAX => entries.push_front(e),
                _ => tracing::warn!("skipping unreadable local staff history record"),
            }
        }
        Ok(Self(entries))
    }

    pub(super) fn query(&self, search: &str, event: &str, limit: usize) -> String {
        let needle = search.to_lowercase();
        let mut result = String::from("[");
        for entry in self
            .0
            .iter()
            .rev()
            .filter(|e| event == "all" || e.event == event)
            .filter(|e| {
                needle.is_empty()
                    || e.identity.to_lowercase().contains(&needle)
                    || e.nickname.to_lowercase().contains(&needle)
                    || e.reason.to_lowercase().contains(&needle)
            })
            .take(limit.clamp(1, 100))
        {
            if result.len() > 1 {
                result.push(',');
            }
            result.push_str(&entry.json());
        }
        result.push(']');
        result
    }
}

impl Server {
    pub(super) fn note_player(
        &mut self,
        id: PlayerId,
        event: &str,
        actor: &str,
        reason: &str,
        duration: Option<Duration>,
    ) {
        if let Some(client) = self.clients.get(&id) {
            self.add_history(Entry {
                serial: 0,
                created: BanList::now_unix_secs(),
                identity: client.identity_id.as_str().to_owned(),
                nickname: client.nickname.clone(),
                event: event.to_owned(),
                actor: actor.to_owned(),
                reason: reason.chars().take(256).collect(),
                duration: duration.map(|d| d.as_secs()),
            });
        }
    }

    pub(super) fn note_unban(&mut self, identity: &str, actor: &str) {
        let nickname = self
            .history
            .0
            .iter()
            .rev()
            .find(|e| e.identity.eq_ignore_ascii_case(identity))
            .map(|e| e.nickname.clone())
            .unwrap_or_default();
        self.add_history(Entry {
            serial: 0,
            created: BanList::now_unix_secs(),
            identity: identity.to_owned(),
            nickname,
            event: "unban".to_owned(),
            actor: actor.to_owned(),
            reason: String::new(),
            duration: None,
        });
    }

    fn add_history(&mut self, mut entry: Entry) {
        entry.serial = self
            .history
            .0
            .back()
            .map_or(1, |e| e.serial.saturating_add(1));
        if let Some(db) = self.db_handle() {
            db.enqueue_history(entry.clone());
        }
        if self.history.0.len() >= CAPACITY {
            self.history.0.pop_front();
        }
        self.history.0.push_back(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_overwrites_oldest_slot_and_ignores_corrupt_entries() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE server_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO server_meta VALUES ('staff.history.bad', '{');",
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        for serial in 1..=257 {
            Entry {
                serial,
                created: 55,
                identity: format!("cta:user{serial}"),
                nickname: "Alex".into(),
                event: "warn".into(),
                actor: "mod".into(),
                reason: "A \"private\" warning".into(),
                duration: None,
            }
            .save(&tx)
            .unwrap();
        }
        tx.commit().unwrap();
        let history = History::load(&db).unwrap();
        assert_eq!(history.0.len(), CAPACITY);
        assert_eq!(history.0.front().unwrap().serial, 2);
        let hit = history.query("PRIVATE", "warn", 1);
        assert!(hit.contains("cta:user257"));
        assert!(hit.contains(r#"A \"private\" warning"#));
        assert_eq!(
            history.query("", "all", 999).matches("cta:user").count(),
            100
        );
    }
}
