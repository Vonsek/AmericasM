//! Server-authoritative persistent player blocking registry with O(1) hot-path voice/text
//! filtering, privacy-preserving server-scoped opaque IDs, and bounded SQLite persistence.
//!
//! # Security & Privacy Guarantees
//! - Every connected player is assigned a deterministic server-scoped [`OpaqueBlockId`]
//!   (`blk:<32-hex>`) derived via keyed BLAKE3 from the server's private [`ServerBlockSecret`]
//!   and the player's authenticated Ed25519 [`PlayerIdentityId`].
//! - Raw Ed25519 public keys and global `cta:<32-hex>` IDs are **never** sent to other players.
//! - Numeric [`PlayerId`]s are strictly scoped to the live session: disconnecting immediately
//!   scrubs the departed `PlayerId` from every O(1) active filter table so an unrelated player
//!   inheriting that `PlayerId` is never blocked.
//! - Essential announcements (`System`, `AdminAnnouncement`, `EssentialBroadcast`) are **never**
//!   suppressed even if the triggering staff member's personal account is blocked.

use std::collections::{HashMap, HashSet};

use americasm_proto::{
    BlockChannels, BlockError, BlockRosterPeer, BlockSyncEntry, BlockSyncPacket, BlockUpdatePacket,
    MAX_BLOCKED_PLAYERS_PER_SERVER, MessageOrigin, OpaqueBlockId, PlayerId, PlayerIdentityId,
    ServerBlockScope, ServerBlockSecret, decode_block_sync, decode_block_update,
    encode_block_roster_chunks, encode_block_sync_chunks, sanitize_block_display_name,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Maximum distinct blocker identities tracked in memory by a single server instance.
pub const MAX_SERVER_TRACKED_BLOCKERS: usize = 16_384;

/// Maximum persisted block rows loaded from SQLite on boot (defense-in-depth against corrupted DBs).
pub const MAX_SQLITE_BLOCK_ROWS: usize = 250_000;

/// Server-side persisted block entry keyed by [`OpaqueBlockId`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerBlockRecord {
    pub opaque_id: OpaqueBlockId,
    pub channels: BlockChannels,
    pub last_known_name: String,
    pub updated_at_unix: u64,
}

/// Live connected player identity state tracked by [`ServerBlockRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
struct OnlinePeer {
    player_id: PlayerId,
    identity_id: PlayerIdentityId,
    opaque_id: OpaqueBlockId,
    display_name: String,
}

/// Diagnostic summary returned when loading persisted block entries from SQLite.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerBlockLoadStats {
    pub loaded_entries: usize,
    pub dropped_corrupted: usize,
    pub dropped_over_cap: usize,
}

/// Server-authoritative player block manager with O(1) voice/text recipient filtering.
pub struct ServerBlockRegistry {
    server_scope: ServerBlockScope,
    secret: ServerBlockSecret,
    max_blocks_per_user: usize,

    // Persistent canonical maps (survive disconnects, reconnects, and name changes).
    blocks_by_blocker: HashMap<PlayerIdentityId, HashMap<OpaqueBlockId, ServerBlockRecord>>,
    blockers_of_opaque: HashMap<OpaqueBlockId, HashSet<PlayerIdentityId>>,

    // Live session maps (strictly bound to active numeric `PlayerId`s; scrubbed on disconnect).
    online_by_pid: HashMap<PlayerId, OnlinePeer>,
    online_pids_by_opaque: HashMap<OpaqueBlockId, HashSet<PlayerId>>,
    online_pids_by_identity: HashMap<PlayerIdentityId, HashSet<PlayerId>>,

    // O(1) hot-path tables: `listener_pid -> { target_pid -> BlockChannels }` and reverse index.
    active_by_listener: HashMap<PlayerId, HashMap<PlayerId, BlockChannels>>,
    active_reverse_by_target: HashMap<PlayerId, HashSet<PlayerId>>,
}

impl ServerBlockRegistry {
    /// Creates a new registry scoped to `server_pubkey` and keyed by `secret`.
    pub fn new(server_pubkey: &[u8; 32], secret: ServerBlockSecret) -> Self {
        Self::with_cap(server_pubkey, secret, MAX_BLOCKED_PLAYERS_PER_SERVER)
    }

    /// Opens and hydrates a [`ServerBlockRegistry`] directly from SQLite (`M2-F06-02`):
    /// 1. Ensures the `player_block_meta` and `player_blocks` tables exist.
    /// 2. Atomically loads or generates a cryptographically random 32-byte per-server
    ///    [`ServerBlockSecret`] persisted in SQLite (NEVER a hardcoded constant).
    /// 3. Hydrates all valid persisted block rows into memory with corruption & cap bounds.
    pub fn open_from_sqlite(
        server_pubkey: &[u8; 32],
        conn: &mut Connection,
    ) -> Result<(Self, ServerBlockLoadStats), String> {
        ensure_player_blocks_schema(conn)?;
        let secret = load_or_init_block_secret_sqlite(conn)?;
        let mut registry = Self::new(server_pubkey, secret);
        let stats = registry.load_from_sqlite(conn)?;
        Ok((registry, stats))
    }

    /// Creates a new registry with an explicit per-user blocklist cap (clamped to
    /// `1..=MAX_BLOCKED_PLAYERS_PER_SERVER`).
    pub fn with_cap(
        server_pubkey: &[u8; 32],
        secret: ServerBlockSecret,
        max_blocks_per_user: usize,
    ) -> Self {
        Self {
            server_scope: ServerBlockScope::from_server_pubkey(server_pubkey),
            secret,
            max_blocks_per_user: max_blocks_per_user.clamp(1, MAX_BLOCKED_PLAYERS_PER_SERVER),
            blocks_by_blocker: HashMap::new(),
            blockers_of_opaque: HashMap::new(),
            online_by_pid: HashMap::new(),
            online_pids_by_opaque: HashMap::new(),
            online_pids_by_identity: HashMap::new(),
            active_by_listener: HashMap::new(),
            active_reverse_by_target: HashMap::new(),
        }
    }

    /// Returns this server's public [`ServerBlockScope`] (`srv:<32-hex>`).
    #[inline]
    pub const fn server_scope(&self) -> ServerBlockScope {
        self.server_scope
    }

    /// Returns the per-user maximum number of blocked targets enforced by this registry.
    #[inline]
    pub const fn max_blocks_per_user(&self) -> usize {
        self.max_blocks_per_user
    }

    /// Derives the server-scoped [`OpaqueBlockId`] (`blk:<32-hex>`) for `identity`.
    #[inline]
    pub fn derive_opaque_id(&self, identity: &PlayerIdentityId) -> OpaqueBlockId {
        self.secret.derive_opaque_id(identity)
    }

    /// Looks up the live [`OpaqueBlockId`] of a currently connected `player_id`.
    #[inline]
    pub fn opaque_id_for_player(&self, player_id: PlayerId) -> Option<OpaqueBlockId> {
        self.online_by_pid.get(&player_id).map(|p| p.opaque_id)
    }

    /// Looks up the canonical [`PlayerIdentityId`] of a currently connected `player_id`.
    #[inline]
    pub fn identity_for_player(&self, player_id: PlayerId) -> Option<&PlayerIdentityId> {
        self.online_by_pid.get(&player_id).map(|p| &p.identity_id)
    }

    /// Registers a player joining the server, deriving their server-scoped [`OpaqueBlockId`],
    /// scrubbing any prior occupant of `player_id`, and activating O(1) block filters in both
    /// directions (targets they block and online players who block them).
    pub fn on_player_joined(
        &mut self,
        player_id: PlayerId,
        identity_id: PlayerIdentityId,
        display_name: &str,
    ) -> Result<OpaqueBlockId, BlockError> {
        if !player_id.is_valid() {
            return Err(BlockError::InvalidPlayerId);
        }
        // Defensively clear any prior session that held `player_id` so numeric ID reuse can
        // never inherit stale blocks even if a caller omitted `on_player_left`.
        if self.online_by_pid.contains_key(&player_id) {
            self.on_player_left(player_id);
        }

        let opaque_id = self.secret.derive_opaque_id(&identity_id);
        let clean_name = sanitize_block_display_name(display_name);

        self.online_by_pid.insert(
            player_id,
            OnlinePeer {
                player_id,
                identity_id: identity_id.clone(),
                opaque_id,
                display_name: clean_name.clone(),
            },
        );
        self.online_pids_by_opaque
            .entry(opaque_id)
            .or_default()
            .insert(player_id);
        self.online_pids_by_identity
            .entry(identity_id.clone())
            .or_default()
            .insert(player_id);

        // 1. Activate blocks owned by the joining player against already-online targets.
        let owned_blocks: Vec<(OpaqueBlockId, BlockChannels)> = self
            .blocks_by_blocker
            .get(&identity_id)
            .map(|map| {
                map.values()
                    .filter(|rec| !rec.channels.is_empty())
                    .map(|rec| (rec.opaque_id, rec.channels))
                    .collect()
            })
            .unwrap_or_default();

        for (target_opaque, channels) in owned_blocks {
            if target_opaque == opaque_id {
                continue;
            }
            if let Some(target_pids) = self.online_pids_by_opaque.get(&target_opaque) {
                let pids: Vec<PlayerId> = target_pids.iter().copied().collect();
                for target_pid in pids {
                    if target_pid != player_id {
                        self.insert_active_edge(player_id, target_pid, channels);
                    }
                }
            }
        }

        // 2. Activate blocks held by already-online players against this joining player and
        //    refresh their stored display-name hint so name changes stay accurate.
        let blockers: Vec<PlayerIdentityId> = self
            .blockers_of_opaque
            .get(&opaque_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();

        for blocker_id in blockers {
            if blocker_id == identity_id {
                continue;
            }
            let channels = if let Some(rec) = self
                .blocks_by_blocker
                .get_mut(&blocker_id)
                .and_then(|m| m.get_mut(&opaque_id))
            {
                if !clean_name.is_empty() {
                    rec.last_known_name = clean_name.clone();
                }
                rec.channels
            } else {
                continue;
            };
            if channels.is_empty() {
                continue;
            }
            if let Some(listener_pids) = self.online_pids_by_identity.get(&blocker_id) {
                let pids: Vec<PlayerId> = listener_pids.iter().copied().collect();
                for listener_pid in pids {
                    if listener_pid != player_id {
                        self.insert_active_edge(listener_pid, player_id, channels);
                    }
                }
            }
        }

        Ok(opaque_id)
    }

    /// Updates a live player's display name (e.g., character lock or nickname update) without
    /// altering any active blocks. Returns the updated [`BlockRosterPeer`] for broadcast.
    pub fn on_player_renamed(
        &mut self,
        player_id: PlayerId,
        new_display_name: &str,
    ) -> Option<BlockRosterPeer> {
        let clean = sanitize_block_display_name(new_display_name);
        let peer = self.online_by_pid.get_mut(&player_id)?;
        peer.display_name = clean.clone();
        let opaque_id = peer.opaque_id;
        let updated = BlockRosterPeer {
            player_id,
            opaque_id,
            display_name: clean.clone(),
        };

        if let Some(blockers) = self.blockers_of_opaque.get(&opaque_id) {
            for blocker_id in blockers {
                if let Some(rec) = self
                    .blocks_by_blocker
                    .get_mut(blocker_id)
                    .and_then(|m| m.get_mut(&opaque_id))
                    && !clean.is_empty()
                {
                    rec.last_known_name = clean.clone();
                }
            }
        }

        Some(updated)
    }

    /// Unregisters a departed player and scrubs every active `PlayerId` edge referencing them,
    /// while preserving all persistent [`OpaqueBlockId`] block records.
    pub fn on_player_left(&mut self, player_id: PlayerId) {
        if let Some(peer) = self.online_by_pid.remove(&player_id) {
            if let Some(set) = self.online_pids_by_opaque.get_mut(&peer.opaque_id) {
                set.remove(&player_id);
                if set.is_empty() {
                    self.online_pids_by_opaque.remove(&peer.opaque_id);
                }
            }
            if let Some(set) = self.online_pids_by_identity.get_mut(&peer.identity_id) {
                set.remove(&player_id);
                if set.is_empty() {
                    self.online_pids_by_identity.remove(&peer.identity_id);
                }
            }
        }

        // Scrub outgoing edges (targets this player blocked).
        if let Some(targets) = self.active_by_listener.remove(&player_id) {
            for target_pid in targets.into_keys() {
                if let Some(listeners) = self.active_reverse_by_target.get_mut(&target_pid) {
                    listeners.remove(&player_id);
                    if listeners.is_empty() {
                        self.active_reverse_by_target.remove(&target_pid);
                    }
                }
            }
        }

        // Scrub incoming edges (listeners who blocked this departing PlayerId).
        if let Some(listeners) = self.active_reverse_by_target.remove(&player_id) {
            for listener_pid in listeners {
                if let Some(targets) = self.active_by_listener.get_mut(&listener_pid) {
                    targets.remove(&player_id);
                    if targets.is_empty() {
                        self.active_by_listener.remove(&listener_pid);
                    }
                }
            }
        }
    }

    /// Sets or clears a block from an online `blocker_pid` against `target_opaque`.
    pub fn set_block(
        &mut self,
        blocker_pid: PlayerId,
        target_opaque: OpaqueBlockId,
        channels: BlockChannels,
        now_unix: u64,
    ) -> Result<BlockUpdatePacket, BlockError> {
        let Some(blocker) = self.online_by_pid.get(&blocker_pid).cloned() else {
            return Err(BlockError::UnknownPlayer(blocker_pid));
        };
        if blocker.opaque_id == target_opaque {
            return Err(BlockError::CannotBlockSelf);
        }

        let target_name = self
            .online_pids_by_opaque
            .get(&target_opaque)
            .and_then(|pids| pids.iter().next().copied())
            .and_then(|pid| self.online_by_pid.get(&pid))
            .map(|p| p.display_name.clone())
            .unwrap_or_default();

        self.set_block_for_identity(
            &blocker.identity_id,
            target_opaque,
            channels,
            &target_name,
            now_unix,
        )?;

        Ok(BlockUpdatePacket {
            opaque_id: target_opaque,
            channels,
        })
    }

    /// Convenience helper resolving an online `target_pid` to its [`OpaqueBlockId`] before
    /// applying `channels`. Never falls back to numeric `PlayerId` tracking.
    pub fn set_block_by_player_id(
        &mut self,
        blocker_pid: PlayerId,
        target_pid: PlayerId,
        channels: BlockChannels,
        now_unix: u64,
    ) -> Result<BlockUpdatePacket, BlockError> {
        if !target_pid.is_valid() {
            return Err(BlockError::InvalidPlayerId);
        }
        if blocker_pid == target_pid {
            return Err(BlockError::CannotBlockSelf);
        }
        let Some(target_opaque) = self.opaque_id_for_player(target_pid) else {
            return Err(BlockError::UnknownPlayer(target_pid));
        };
        self.set_block(blocker_pid, target_opaque, channels, now_unix)
    }

    /// Directly mutates the persisted block map for `blocker_identity` and updates any active
    /// live-session O(1) filter edges immediately.
    pub fn set_block_for_identity(
        &mut self,
        blocker_identity: &PlayerIdentityId,
        target_opaque: OpaqueBlockId,
        channels: BlockChannels,
        display_name_hint: &str,
        now_unix: u64,
    ) -> Result<(), BlockError> {
        if self.secret.derive_opaque_id(blocker_identity) == target_opaque {
            return Err(BlockError::CannotBlockSelf);
        }

        if channels.is_empty() {
            if let Some(map) = self.blocks_by_blocker.get_mut(blocker_identity) {
                map.remove(&target_opaque);
                if map.is_empty() {
                    self.blocks_by_blocker.remove(blocker_identity);
                }
            }
            if let Some(set) = self.blockers_of_opaque.get_mut(&target_opaque) {
                set.remove(blocker_identity);
                if set.is_empty() {
                    self.blockers_of_opaque.remove(&target_opaque);
                }
            }
            self.remove_active_edges_for_pair(blocker_identity, target_opaque);
            return Ok(());
        }

        if !self.blocks_by_blocker.contains_key(blocker_identity)
            && self.blocks_by_blocker.len() >= MAX_SERVER_TRACKED_BLOCKERS
        {
            return Err(BlockError::BlockListFull {
                cap: MAX_SERVER_TRACKED_BLOCKERS,
            });
        }

        let clean_hint = sanitize_block_display_name(display_name_hint);
        let map = self
            .blocks_by_blocker
            .entry(blocker_identity.clone())
            .or_default();

        if !map.contains_key(&target_opaque) && map.len() >= self.max_blocks_per_user {
            return Err(BlockError::BlockListFull {
                cap: self.max_blocks_per_user,
            });
        }

        let existing_name = map
            .get(&target_opaque)
            .map(|r| r.last_known_name.clone())
            .unwrap_or_default();
        let last_known_name = if !clean_hint.is_empty() {
            clean_hint
        } else {
            existing_name
        };

        map.insert(
            target_opaque,
            ServerBlockRecord {
                opaque_id: target_opaque,
                channels,
                last_known_name,
                updated_at_unix: now_unix,
            },
        );
        self.blockers_of_opaque
            .entry(target_opaque)
            .or_default()
            .insert(blocker_identity.clone());

        self.upsert_active_edges_for_pair(blocker_identity, target_opaque, channels);
        Ok(())
    }

    /// Decodes and applies an incremental client [`EVENT_PLAYER_BLOCK_UPDATE`] wire payload.
    pub fn apply_client_update_payload(
        &mut self,
        blocker_pid: PlayerId,
        payload: &[u8],
        now_unix: u64,
    ) -> Result<BlockUpdatePacket, BlockError> {
        let update = decode_block_update(payload)?;
        self.set_block(blocker_pid, update.opaque_id, update.channels, now_unix)
    }

    /// Decodes and applies a client [`EVENT_PLAYER_BLOCK_SYNC`] wire payload.
    pub fn apply_client_sync_payload(
        &mut self,
        blocker_pid: PlayerId,
        payload: &[u8],
        now_unix: u64,
    ) -> Result<usize, BlockError> {
        let packet = decode_block_sync(payload)?;
        self.apply_client_sync_packet(blocker_pid, &packet, now_unix)
    }

    /// Applies a decoded [`BlockSyncPacket`] from `blocker_pid`, enforcing self-block exclusion
    /// and [`Self::max_blocks_per_user`]. Returns the count of entries accepted from this chunk.
    pub fn apply_client_sync_packet(
        &mut self,
        blocker_pid: PlayerId,
        packet: &BlockSyncPacket,
        now_unix: u64,
    ) -> Result<usize, BlockError> {
        let Some(blocker) = self.online_by_pid.get(&blocker_pid).cloned() else {
            return Err(BlockError::UnknownPlayer(blocker_pid));
        };

        if packet.full_replace {
            self.clear_blocks_for_identity(&blocker.identity_id);
        }

        let mut applied = 0usize;
        for entry in &packet.entries {
            if entry.opaque_id == blocker.opaque_id {
                continue;
            }
            match self.set_block(blocker_pid, entry.opaque_id, entry.channels, now_unix) {
                Ok(_) => applied += 1,
                Err(BlockError::BlockListFull { .. }) => break,
                Err(err) => return Err(err),
            }
        }
        Ok(applied)
    }

    /// Removes all persisted and active blocks owned by `blocker_identity`.
    pub fn clear_blocks_for_identity(&mut self, blocker_identity: &PlayerIdentityId) {
        if let Some(old) = self.blocks_by_blocker.remove(blocker_identity) {
            for target_opaque in old.into_keys() {
                if let Some(set) = self.blockers_of_opaque.get_mut(&target_opaque) {
                    set.remove(blocker_identity);
                    if set.is_empty() {
                        self.blockers_of_opaque.remove(&target_opaque);
                    }
                }
                self.remove_active_edges_for_pair(blocker_identity, target_opaque);
            }
        }
    }

    /// O(1) hot-path check: returns `true` when `listener_pid` currently blocks voice from
    /// `speaker_pid`. Server/invalid IDs and self are never blocked.
    #[inline]
    pub fn is_voice_blocked(&self, listener_pid: PlayerId, speaker_pid: PlayerId) -> bool {
        if !listener_pid.is_valid() || !speaker_pid.is_valid() || listener_pid == speaker_pid {
            return false;
        }
        self.active_by_listener
            .get(&listener_pid)
            .and_then(|targets| targets.get(&speaker_pid))
            .is_some_and(|ch| ch.blocks_voice())
    }

    /// O(1) hot-path check: returns `true` when `listener_pid` currently blocks text from
    /// `origin`. Essential announcements (`System`, `AdminAnnouncement`, `EssentialBroadcast`)
    /// ALWAYS return `false`.
    #[inline]
    pub fn is_text_blocked(&self, listener_pid: PlayerId, origin: MessageOrigin) -> bool {
        if origin.is_essential() {
            return false;
        }
        let Some(sender_pid) = origin.blockable_player() else {
            return false;
        };
        if !listener_pid.is_valid() || listener_pid == sender_pid {
            return false;
        }
        self.active_by_listener
            .get(&listener_pid)
            .and_then(|targets| targets.get(&sender_pid))
            .is_some_and(|ch| ch.blocks_text())
    }

    /// In-place O(R) filter (with O(1) per-recipient check) removing any recipient who has
    /// `speaker_pid` voice-blocked. Call right after `VoiceRouter::route_recipients_in_bucket_into`.
    pub fn filter_voice_recipients(&self, speaker_pid: PlayerId, recipients: &mut Vec<PlayerId>) {
        if !speaker_pid.is_valid() || !self.active_reverse_by_target.contains_key(&speaker_pid) {
            return;
        }
        recipients.retain(|&lid| !self.is_voice_blocked(lid, speaker_pid));
    }

    /// In-place O(R) filter removing any recipient who has `origin` text-blocked. Essential
    /// announcements (`System`, `AdminAnnouncement`, `EssentialBroadcast`) are never filtered.
    pub fn filter_text_recipients(&self, origin: MessageOrigin, recipients: &mut Vec<PlayerId>) {
        let Some(sender_pid) = origin.blockable_player() else {
            return;
        };
        if !self.active_reverse_by_target.contains_key(&sender_pid) {
            return;
        }
        recipients.retain(|&lid| !self.is_text_blocked(lid, origin));
    }

    /// Returns a snapshot of persisted blocks for `blocker_identity`, sorted by `opaque_id`.
    pub fn blocks_for_identity(
        &self,
        blocker_identity: &PlayerIdentityId,
    ) -> Vec<ServerBlockRecord> {
        let mut out: Vec<ServerBlockRecord> = self
            .blocks_by_blocker
            .get(blocker_identity)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        out.sort_by_key(|r| r.opaque_id);
        out
    }

    /// Builds MTU-safe [`EVENT_PLAYER_BLOCK_ROSTER`] snapshot payloads for a newly joined client.
    pub fn build_welcome_roster_chunks(&self) -> Vec<Vec<u8>> {
        let mut peers: Vec<BlockRosterPeer> = self
            .online_by_pid
            .values()
            .map(|p| BlockRosterPeer {
                player_id: p.player_id,
                opaque_id: p.opaque_id,
                display_name: p.display_name.clone(),
            })
            .collect();
        peers.sort_by_key(|p| p.player_id);
        encode_block_roster_chunks(true, self.server_scope, &peers)
    }

    /// Builds an incremental single-peer [`EVENT_PLAYER_BLOCK_ROSTER`] payload for `player_id`.
    pub fn build_peer_roster_payload(&self, player_id: PlayerId) -> Option<Vec<u8>> {
        let peer = self.online_by_pid.get(&player_id)?;
        let entry = BlockRosterPeer {
            player_id: peer.player_id,
            opaque_id: peer.opaque_id,
            display_name: peer.display_name.clone(),
        };
        encode_block_roster_chunks(false, self.server_scope, &[entry])
            .into_iter()
            .next()
    }

    /// Builds MTU-safe [`EVENT_PLAYER_BLOCK_SYNC`] chunks (`full_replace = true`) representing
    /// server-persisted blocks for `blocker_identity`.
    pub fn build_sync_chunks_for_identity(
        &self,
        blocker_identity: &PlayerIdentityId,
    ) -> Vec<Vec<u8>> {
        let entries: Vec<BlockSyncEntry> = self
            .blocks_for_identity(blocker_identity)
            .into_iter()
            .map(|r| BlockSyncEntry {
                opaque_id: r.opaque_id,
                channels: r.channels,
            })
            .collect();
        encode_block_sync_chunks(true, &entries)
    }

    /// Builds non-destructive merge [`EVENT_PLAYER_BLOCK_SYNC`] chunks (`full_replace = false`)
    /// for pushing server-persisted SQLite blocks to a joining player without wiping local blocks
    /// they may hold on disk. Returns an empty `Vec` when `blocker_identity` has no persisted rows.
    pub fn build_merge_sync_chunks_for_identity(
        &self,
        blocker_identity: &PlayerIdentityId,
    ) -> Vec<Vec<u8>> {
        let entries: Vec<BlockSyncEntry> = self
            .blocks_for_identity(blocker_identity)
            .into_iter()
            .map(|r| BlockSyncEntry {
                opaque_id: r.opaque_id,
                channels: r.channels,
            })
            .collect();
        if entries.is_empty() {
            return Vec::new();
        }
        encode_block_sync_chunks(false, &entries)
    }

    /// Loads persisted block rows from SQLite into memory with strict corruption & cap bounds.
    pub fn load_from_sqlite(&mut self, conn: &Connection) -> Result<ServerBlockLoadStats, String> {
        ensure_player_blocks_schema(conn)?;
        let mut stmt = conn
            .prepare(
                "SELECT blocker_identity, opaque_id, channels, last_known_name, updated_at \
                 FROM player_blocks \
                 ORDER BY blocker_identity ASC, updated_at DESC, opaque_id ASC \
                 LIMIT ?1",
            )
            .map_err(|e| format!("prepare player_blocks select: {e}"))?;

        let rows = stmt
            .query_map(params![MAX_SQLITE_BLOCK_ROWS as i64], |row| {
                let blocker_raw: String = row.get(0)?;
                let opaque_raw: String = row.get(1)?;
                let channels_raw: i64 = row.get(2)?;
                let name_raw: String = row.get(3)?;
                let updated_raw: i64 = row.get(4)?;
                Ok((blocker_raw, opaque_raw, channels_raw, name_raw, updated_raw))
            })
            .map_err(|e| format!("query player_blocks: {e}"))?;

        let mut stats = ServerBlockLoadStats::default();
        for item in rows {
            let Ok((blocker_raw, opaque_raw, channels_raw, name_raw, updated_raw)) = item else {
                stats.dropped_corrupted += 1;
                continue;
            };
            let Some(blocker_id) = PlayerIdentityId::parse(&blocker_raw) else {
                stats.dropped_corrupted += 1;
                continue;
            };
            let Some(opaque_id) = OpaqueBlockId::parse(&opaque_raw) else {
                stats.dropped_corrupted += 1;
                continue;
            };
            let Ok(ch_u8) = u8::try_from(channels_raw) else {
                stats.dropped_corrupted += 1;
                continue;
            };
            let Some(channels) = BlockChannels::from_bits(ch_u8) else {
                stats.dropped_corrupted += 1;
                continue;
            };
            if channels.is_empty() {
                stats.dropped_corrupted += 1;
                continue;
            }
            let updated_at = u64::try_from(updated_raw).unwrap_or(0);
            match self.set_block_for_identity(
                &blocker_id,
                opaque_id,
                channels,
                &name_raw,
                updated_at,
            ) {
                Ok(()) => stats.loaded_entries += 1,
                Err(BlockError::BlockListFull { .. }) => stats.dropped_over_cap += 1,
                Err(_) => stats.dropped_corrupted += 1,
            }
        }
        Ok(stats)
    }

    /// Persists the complete blocklist of `blocker_identity` into SQLite inside an atomic
    /// `IMMEDIATE` transaction.
    pub fn persist_blocker_to_sqlite(
        &self,
        conn: &mut Connection,
        blocker_identity: &PlayerIdentityId,
    ) -> Result<(), String> {
        let records = self.blocks_for_identity(blocker_identity);
        save_blocker_records_sqlite(conn, blocker_identity, &records)
    }

    fn insert_active_edge(
        &mut self,
        listener_pid: PlayerId,
        target_pid: PlayerId,
        channels: BlockChannels,
    ) {
        self.active_by_listener
            .entry(listener_pid)
            .or_default()
            .insert(target_pid, channels);
        self.active_reverse_by_target
            .entry(target_pid)
            .or_default()
            .insert(listener_pid);
    }

    fn upsert_active_edges_for_pair(
        &mut self,
        blocker_identity: &PlayerIdentityId,
        target_opaque: OpaqueBlockId,
        channels: BlockChannels,
    ) {
        let Some(listener_pids) = self.online_pids_by_identity.get(blocker_identity) else {
            return;
        };
        let Some(target_pids) = self.online_pids_by_opaque.get(&target_opaque) else {
            return;
        };
        let listeners: Vec<PlayerId> = listener_pids.iter().copied().collect();
        let targets: Vec<PlayerId> = target_pids.iter().copied().collect();
        for lpid in listeners {
            for &tpid in &targets {
                if lpid != tpid {
                    self.insert_active_edge(lpid, tpid, channels);
                }
            }
        }
    }

    fn remove_active_edges_for_pair(
        &mut self,
        blocker_identity: &PlayerIdentityId,
        target_opaque: OpaqueBlockId,
    ) {
        let Some(listener_pids) = self.online_pids_by_identity.get(blocker_identity) else {
            return;
        };
        let Some(target_pids) = self.online_pids_by_opaque.get(&target_opaque) else {
            return;
        };
        let listeners: Vec<PlayerId> = listener_pids.iter().copied().collect();
        let targets: Vec<PlayerId> = target_pids.iter().copied().collect();
        for lpid in listeners {
            for &tpid in &targets {
                if let Some(map) = self.active_by_listener.get_mut(&lpid) {
                    map.remove(&tpid);
                    if map.is_empty() {
                        self.active_by_listener.remove(&lpid);
                    }
                }
                if let Some(rev) = self.active_reverse_by_target.get_mut(&tpid) {
                    rev.remove(&lpid);
                    if rev.is_empty() {
                        self.active_reverse_by_target.remove(&tpid);
                    }
                }
            }
        }
    }
}

/// Ensures the SQLite schema for persistent server-side player blocks and secret metadata exists.
pub fn ensure_player_blocks_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS player_block_meta (
            meta_key TEXT PRIMARY KEY,
            meta_value BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS player_blocks (
            blocker_identity TEXT NOT NULL,
            opaque_id TEXT NOT NULL,
            channels INTEGER NOT NULL,
            last_known_name TEXT NOT NULL DEFAULT '',
            updated_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (blocker_identity, opaque_id)
        );
        CREATE INDEX IF NOT EXISTS idx_player_blocks_opaque
            ON player_blocks (opaque_id);",
    )
    .map_err(|e| format!("create player_blocks schema: {e}"))
}

/// Loads or atomically initializes the 32-byte server block secret stored inside SQLite.
pub fn load_or_init_block_secret_sqlite(
    conn: &mut Connection,
) -> Result<ServerBlockSecret, String> {
    ensure_player_blocks_schema(conn)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin player_block_meta tx: {e}"))?;

    let existing: Option<Vec<u8>> = tx
        .query_row(
            "SELECT meta_value FROM player_block_meta WHERE meta_key = 'block_token_secret_v1'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("read player_block_meta secret: {e}"))?;

    let secret = if let Some(mut raw) = existing {
        if raw.len() != 32 {
            return Err(format!(
                "corrupted block_token_secret_v1 length: {} (expected 32)",
                raw.len()
            ));
        }
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&raw);
        raw.fill(0);
        std::hint::black_box(&mut raw);
        ServerBlockSecret::from_secret_bytes(bytes)
    } else {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|e| format!("CSPRNG failed: {e}"))?;
        tx.execute(
            "INSERT INTO player_block_meta (meta_key, meta_value) VALUES ('block_token_secret_v1', ?1)",
            params![raw.as_slice()],
        )
        .map_err(|e| format!("insert player_block_meta secret: {e}"))?;
        let s = ServerBlockSecret::from_secret_bytes(raw);
        raw.fill(0);
        std::hint::black_box(&mut raw);
        s
    };

    tx.commit()
        .map_err(|e| format!("commit player_block_meta tx: {e}"))?;
    Ok(secret)
}

/// Atomically replaces all persisted SQLite rows for `blocker_identity` inside an active
/// SQLite transaction.
pub fn save_blocker_records_in_tx(
    tx: &rusqlite::Transaction<'_>,
    blocker_identity: &PlayerIdentityId,
    records: &[ServerBlockRecord],
) -> Result<(), String> {
    tx.execute(
        "DELETE FROM player_blocks WHERE blocker_identity = ?1",
        params![blocker_identity.as_str()],
    )
    .map_err(|e| format!("delete old player_blocks rows: {e}"))?;

    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO player_blocks \
                 (blocker_identity, opaque_id, channels, last_known_name, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|e| format!("prepare player_blocks insert: {e}"))?;
        for rec in records
            .iter()
            .filter(|r| !r.channels.is_empty())
            .take(MAX_BLOCKED_PLAYERS_PER_SERVER)
        {
            stmt.execute(params![
                blocker_identity.as_str(),
                rec.opaque_id.to_prefixed_string(),
                i64::from(rec.channels.bits()),
                sanitize_block_display_name(&rec.last_known_name),
                i64::try_from(rec.updated_at_unix).unwrap_or(i64::MAX),
            ])
            .map_err(|e| format!("insert player_blocks row: {e}"))?;
        }
    }
    Ok(())
}

/// Atomically replaces all persisted SQLite rows for `blocker_identity`.
pub fn save_blocker_records_sqlite(
    conn: &mut Connection,
    blocker_identity: &PlayerIdentityId,
    records: &[ServerBlockRecord],
) -> Result<(), String> {
    ensure_player_blocks_schema(conn)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin player_blocks save tx: {e}"))?;
    save_blocker_records_in_tx(&tx, blocker_identity, records)?;
    tx.commit()
        .map_err(|e| format!("commit player_blocks save tx: {e}"))
}
