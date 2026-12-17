//! Server Lua natives for fightable server peds and per-player audio.
//!
//! Ped health: `SetPedHealth`, `GetPedHealth`, `SetPedMaxHealth`, `GetPedMaxHealth`,
//! `SetPedInvincible` and `IsPedDead` work on peds the calling resource spawned with
//! `SpawnServerPed`, and need the `ped_damage` capability. The server decides every hit and
//! tells the owning resource through `pedDamaged` and `pedDied`.
//!
//! Audio: `SetPlayerGameVolume`, `SetPlayerAudioMuted`, `GetPlayerGameVolume`,
//! `IsPlayerAudioMuted`, `PlayPlayerSound`, `StopPlayerSound` and `StopAllPlayerSounds` need the
//! `audio` capability. Sounds are files the resource itself ships to clients.

use std::sync::Arc;

use americasm_proto::NetEntityId;
use americasm_scripting::{ResourceCapability, ServerWorldOp, valid_sound_path};
use mlua::{Lua, Table, Value};

use crate::{
    LockRecover, LuaScriptRuntime, MAX_PENDING_OPS, PlayerAudioView, parse_lua_non_neg_int,
    parse_lua_play_sound_opts, parse_lua_player_id,
};

/// Highest health pool a script can give a ped.
const MAX_PED_HEALTH: f64 = 10_000.0;

/// A `ServerPed` net id from a script value; `None` for anything that cannot be one.
fn ped_net_id(raw: Value) -> Option<NetEntityId> {
    let id = parse_lua_non_neg_int(raw).ok()?;
    u32::try_from(id)
        .ok()
        .filter(|&v| v != 0)
        .map(NetEntityId)
}

/// A health value from a script number, clamped to `0..=MAX_PED_HEALTH`.
fn health_value(raw: f64) -> Option<f32> {
    raw.is_finite()
        .then(|| raw.clamp(0.0, MAX_PED_HEALTH) as f32)
}

impl LuaScriptRuntime {
    pub(crate) fn install_ped_health_natives(
        &self,
        lua: &Lua,
        globals: &Table,
        res_arc: &Arc<str>,
    ) -> mlua::Result<()> {
        // `SetPedHealth(netId, health)`: 0 kills the ped, above 0 heals or revives it.
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPedHealth",
                lua.create_function(move |_, (raw_id, raw_hp): (Value, f64)| {
                    let (Some(net_id), Some(health)) = (ped_net_id(raw_id), health_value(raw_hp))
                    else {
                        return Ok(false);
                    };
                    let mut guard = bridge.lock_recover();
                    let br = &mut *guard;
                    br.check_capability(&res, ResourceCapability::PedDamage)?;
                    let Some(ped) = br.server_peds.get_mut(&net_id) else {
                        return Ok(false);
                    };
                    if ped.resource != res || br.world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    let health = health.min(ped.max_health);
                    ped.health = health;
                    ped.dead = health <= 0.0;
                    br.world_ops.push((
                        Arc::clone(&res),
                        ServerWorldOp::SetServerPedHealth {
                            resource: res.to_string(),
                            net_id,
                            health,
                        },
                    ));
                    Ok(true)
                })?,
            )?;
        }
        // `SetPedMaxHealth(netId, max)`: resizes the pool; health above the new size drops to it.
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPedMaxHealth",
                lua.create_function(move |_, (raw_id, raw_max): (Value, f64)| {
                    let (Some(net_id), Some(max_health)) =
                        (ped_net_id(raw_id), health_value(raw_max))
                    else {
                        return Ok(false);
                    };
                    if max_health < 1.0 {
                        return Ok(false);
                    }
                    let mut guard = bridge.lock_recover();
                    let br = &mut *guard;
                    br.check_capability(&res, ResourceCapability::PedDamage)?;
                    let Some(ped) = br.server_peds.get_mut(&net_id) else {
                        return Ok(false);
                    };
                    if ped.resource != res || br.world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    ped.max_health = max_health;
                    ped.health = ped.health.min(max_health);
                    br.world_ops.push((
                        Arc::clone(&res),
                        ServerWorldOp::SetServerPedMaxHealth {
                            resource: res.to_string(),
                            net_id,
                            max_health,
                        },
                    ));
                    Ok(true)
                })?,
            )?;
        }
        // `SetPedInvincible(netId, invincible)`: an invincible ped takes no damage from players.
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPedInvincible",
                lua.create_function(move |_, (raw_id, invincible): (Value, bool)| {
                    let Some(net_id) = ped_net_id(raw_id) else {
                        return Ok(false);
                    };
                    let mut guard = bridge.lock_recover();
                    let br = &mut *guard;
                    br.check_capability(&res, ResourceCapability::PedDamage)?;
                    let Some(ped) = br.server_peds.get_mut(&net_id) else {
                        return Ok(false);
                    };
                    if ped.resource != res || br.world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    ped.invincible = invincible;
                    br.world_ops.push((
                        Arc::clone(&res),
                        ServerWorldOp::SetServerPedInvincible {
                            resource: res.to_string(),
                            net_id,
                            invincible,
                        },
                    ));
                    Ok(true)
                })?,
            )?;
        }
        // Readers: `GetPedHealth`, `GetPedMaxHealth` (number or nil) and `IsPedDead` (boolean)
        // for the calling resource's own peds.
        for (name, field) in [("GetPedHealth", 0u8), ("GetPedMaxHealth", 1u8)] {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                name,
                lua.create_function(move |_, raw_id: Value| {
                    let Some(net_id) = ped_net_id(raw_id) else {
                        return Ok(None);
                    };
                    let br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::PedDamage)?;
                    Ok(br
                        .server_peds
                        .get(&net_id)
                        .filter(|p| p.resource == res)
                        .map(|p| {
                            f64::from(if field == 0 {
                                p.health
                            } else {
                                p.max_health
                            })
                        }))
                })?,
            )?;
        }
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "IsPedDead",
                lua.create_function(move |_, raw_id: Value| {
                    let Some(net_id) = ped_net_id(raw_id) else {
                        return Ok(false);
                    };
                    let br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::PedDamage)?;
                    Ok(br
                        .server_peds
                        .get(&net_id)
                        .is_some_and(|p| p.resource == res && p.dead))
                })?,
            )?;
        }
        Ok(())
    }

    pub(crate) fn install_audio_natives(
        &self,
        lua: &Lua,
        globals: &Table,
        res_arc: &Arc<str>,
    ) -> mlua::Result<()> {
        // `SetPlayerGameVolume(src, volume)`: the game's own sound, 0.0 (silent) to 1.0 (normal).
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPlayerGameVolume",
                lua.create_function(move |_, (raw_target, volume): (Value, f64)| {
                    let Ok(target_id) = parse_lua_player_id(raw_target) else {
                        return Ok(false);
                    };
                    if !volume.is_finite() {
                        return Ok(false);
                    }
                    let volume = volume.clamp(0.0, 1.0) as f32;
                    let mut br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::Audio)?;
                    if br.world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    br.player_audio
                        .entry(target_id)
                        .or_insert(PlayerAudioView {
                            volume: 1.0,
                            muted: false,
                        })
                        .volume = volume;
                    br.world_ops.push((
                        Arc::clone(&res),
                        ServerWorldOp::SetPlayerGameVolume {
                            resource: res.to_string(),
                            target_id,
                            volume,
                        },
                    ));
                    Ok(true)
                })?,
            )?;
        }
        // `SetPlayerAudioMuted(src, muted)`: silences the game (world, radio, weapons) but not
        // voice chat or sounds played with `PlayPlayerSound`.
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPlayerAudioMuted",
                lua.create_function(move |_, (raw_target, muted): (Value, bool)| {
                    let Ok(target_id) = parse_lua_player_id(raw_target) else {
                        return Ok(false);
                    };
                    let mut br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::Audio)?;
                    if br.world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    br.player_audio
                        .entry(target_id)
                        .or_insert(PlayerAudioView {
                            volume: 1.0,
                            muted: false,
                        })
                        .muted = muted;
                    br.world_ops.push((
                        Arc::clone(&res),
                        ServerWorldOp::SetPlayerAudioMuted {
                            resource: res.to_string(),
                            target_id,
                            muted,
                        },
                    ));
                    Ok(true)
                })?,
            )?;
        }
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerGameVolume",
                lua.create_function(move |_, raw_target: Value| {
                    let Ok(target_id) = parse_lua_player_id(raw_target) else {
                        return Ok(None);
                    };
                    let br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::Audio)?;
                    if !br.player_healths.contains_key(&target_id) {
                        return Ok(None);
                    }
                    Ok(Some(f64::from(
                        br.player_audio.get(&target_id).map_or(1.0, |a| a.volume),
                    )))
                })?,
            )?;
        }
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "IsPlayerAudioMuted",
                lua.create_function(move |_, raw_target: Value| {
                    let Ok(target_id) = parse_lua_player_id(raw_target) else {
                        return Ok(false);
                    };
                    let br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::Audio)?;
                    Ok(br.player_audio.get(&target_id).is_some_and(|a| a.muted))
                })?,
            )?;
        }
        // `PlayPlayerSound(src, file, opts?)` -> sound id (or nil). `file` is one of this
        // resource's `[nui] files` or `[stream] assets`, `.ogg` or `.wav`.
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "PlayPlayerSound",
                lua.create_function(
                    move |_, (raw_target, file, raw_opts): (Value, String, Option<Table>)| {
                        let Ok(target_id) = parse_lua_player_id(raw_target) else {
                            return Ok(None);
                        };
                        let file = file.trim().trim_start_matches("./").to_owned();
                        if !valid_sound_path(&file) {
                            return Ok(None);
                        }
                        let opts = parse_lua_play_sound_opts(raw_opts);
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::Audio)?;
                        if br.world_ops.len() >= MAX_PENDING_OPS {
                            return Ok(None);
                        }
                        let sound_id = br.next_sound_id.max(1);
                        br.next_sound_id = sound_id.wrapping_add(1).max(1);
                        br.world_ops.push((
                            Arc::clone(&res),
                            ServerWorldOp::PlayPlayerSound {
                                resource: res.to_string(),
                                target_id,
                                sound_id,
                                file,
                                opts,
                            },
                        ));
                        Ok(Some(i64::from(sound_id)))
                    },
                )?,
            )?;
        }
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "StopPlayerSound",
                lua.create_function(move |_, (raw_target, raw_id): (Value, Value)| {
                    let Ok(target_id) = parse_lua_player_id(raw_target) else {
                        return Ok(false);
                    };
                    let Some(sound_id) = parse_lua_non_neg_int(raw_id)
                        .ok()
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|&v| v != 0)
                    else {
                        return Ok(false);
                    };
                    let mut br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::Audio)?;
                    if br.world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    br.world_ops.push((
                        Arc::clone(&res),
                        ServerWorldOp::StopPlayerSound {
                            resource: res.to_string(),
                            target_id,
                            sound_id,
                        },
                    ));
                    Ok(true)
                })?,
            )?;
        }
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "StopAllPlayerSounds",
                lua.create_function(move |_, raw_target: Value| {
                    let Ok(target_id) = parse_lua_player_id(raw_target) else {
                        return Ok(());
                    };
                    let mut br = bridge.lock_recover();
                    br.check_capability(&res, ResourceCapability::Audio)?;
                    if br.world_ops.len() < MAX_PENDING_OPS {
                        br.world_ops.push((
                            Arc::clone(&res),
                            ServerWorldOp::StopAllPlayerSounds {
                                resource: res.to_string(),
                                target_id,
                            },
                        ));
                    }
                    Ok(())
                })?,
            )?;
        }
        Ok(())
    }
}
