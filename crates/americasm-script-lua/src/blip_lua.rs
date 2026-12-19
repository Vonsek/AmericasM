//! Lua side of map blips, FiveM style: `AddBlipForCoord`, `AddBlipForEntity`,
//! `AddBlipForRadius`, `RemoveBlip`, `DoesBlipExist`, the setters (`SetBlipSprite`,
//! `SetBlipColour`, `SetBlipScale`, `SetBlipAsShortRange`, `SetBlipDisplay`, `SetBlipCategory`,
//! `SetBlipAlpha`, `SetBlipRoute`, `SetBlipRouteColour`, `SetBlipCoords`), their getters, and the
//! name text command (`BeginTextCommandSetBlipName`, `AddTextComponentString`,
//! `AddTextComponentSubstringPlayerName`, `EndTextCommandSetBlipName`).
//!
//! A blip is kept whole here ([`BridgeState::blip_looks`]) and handed to the host after each
//! change ([`BlipOp::Put`]); the client draws it with the game's blips. FiveM ids for sprites
//! and colours are mapped in [`americasm_scripting::blips`].
//!
//! FiveM passes blips to `RemoveBlip` by reference; Lua cannot, so it takes the id.

use std::sync::{Arc, Mutex};

use americasm_proto::{MAX_ACTION_COORD_ABS, PlayerId};
use americasm_scripting::ScriptBlip;
use americasm_scripting::blips::{
    self, BLIP_NAME_MAX_BYTES, BlipLook, BlipNameBuilder, clamp_radius, clamp_scale, colour_rgb,
    fivem_sprite_for_style, style_for_fivem_sprite,
};
use mlua::{FromLua, Lua, MultiValue, Table, Value};

use crate::{
    BlipOp, BridgeState, LockRecover, MAX_BLIPS_PER_RESOURCE, MAX_PENDING_OPS, parse_lua_hash_u32,
};

/// Lua registry key of the text command being built (`BeginTextCommand*` / `AddTextComponent*`).
/// A table `{ entry = string, parts = { string, ... } }`; other text commands may share it.
pub const TEXT_COMMAND_KEY: &str = "americasm:text_command";

/// Most components one text command keeps.
const MAX_TEXT_PARTS: usize = 16;

type Bridge = Arc<Mutex<BridgeState>>;

/// A blip id from a script value: a positive whole number.
pub fn blip_id(v: &Value) -> Option<u32> {
    let n = match v {
        Value::Integer(i) => *i,
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => *n as i64,
        _ => return None,
    };
    u32::try_from(n).ok().filter(|&id| id > 0)
}

/// A player server id from an entity value (`AddBlipForEntity`): ped handles are player server
/// ids in AmericasM's FiveM model.
pub fn entity_player(v: &Value) -> Option<u16> {
    blip_id(v).and_then(|id| u16::try_from(id).ok())
}

/// Vehicle handles in client scripts: the network id plus this (see the compat layer).
pub const VEHICLE_HANDLE_BASE: u32 = 0x10_0000;

/// The network id behind a vehicle handle (`AddBlipForEntity(vehicle)`).
pub fn entity_vehicle(v: &Value) -> Option<u32> {
    blip_id(v)
        .and_then(|h| h.checked_sub(VEHICLE_HANDLE_BASE))
        .filter(|&net| net > 0)
}

/// A whole number from a script value (`SetBlipDisplay(blip, 4)`), floats with no fraction too.
fn whole(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(*i),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
        _ => None,
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Nil => false,
        Value::Boolean(b) => *b,
        Value::Integer(i) => *i != 0,
        Value::Number(n) => *n != 0.0,
        _ => true,
    }
}

/// Queues the blip as it is now for the host, folding it into a `Put` of the same blip already
/// queued after its last add or remove.
fn queue_put(br: &mut BridgeState, blip: ScriptBlip) {
    for op in br.blip_ops.iter_mut().rev() {
        match op {
            BlipOp::Put(b) if b.id == blip.id => {
                *b = blip;
                return;
            }
            BlipOp::Add { id, .. } | BlipOp::Remove { id, .. } if *id == blip.id => break,
            _ => {}
        }
    }
    if br.blip_ops.len() < MAX_PENDING_OPS {
        br.blip_ops.push(BlipOp::Put(blip));
    }
}

/// Changes a blip of `res` with `f` and queues it when `f` reports a valid change.
fn edit(bridge: &Bridge, res: &str, id: &Value, f: impl FnOnce(&mut ScriptBlip) -> bool) -> bool {
    let Some(id) = blip_id(id) else {
        return false;
    };
    let mut guard = bridge.lock_recover();
    let br = &mut *guard;
    if !br.blips.get(&id).is_some_and(|owner| owner.as_ref() == res) {
        return false;
    }
    let Some(blip) = br.blip_looks.get_mut(&id) else {
        return false;
    };
    if !f(blip) {
        return false;
    }
    let blip = blip.clone();
    queue_put(br, blip);
    true
}

/// Checks that world coordinates are finite and within `MAX_ACTION_COORD_ABS`.
fn valid_coords(pos: [f32; 3]) -> bool {
    pos.iter()
        .all(|v| v.is_finite() && v.abs() <= MAX_ACTION_COORD_ABS)
}

/// Adds a text component to the open blip name command (`BeginTextCommandSetBlipName`).
/// `false` when no blip name command is open, so the component belongs to another command.
pub(crate) fn push_name_part(lua: &Lua, text: &Value) -> mlua::Result<bool> {
    let Ok(Value::Table(cmd)) = lua.named_registry_value::<Value>(TEXT_COMMAND_KEY) else {
        return Ok(false);
    };
    let text = match text {
        Value::String(s) => cap_text_piece(&s.to_string_lossy()),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        _ => return Ok(true),
    };
    let parts: Table = cmd.get("parts")?;
    if parts.raw_len() < MAX_TEXT_PARTS {
        parts.raw_push(text)?;
    }
    Ok(true)
}

/// Closes an open blip name command without naming a blip: another text command began.
pub(crate) fn close_name_command(lua: &Lua) -> mlua::Result<()> {
    lua.set_named_registry_value(TEXT_COMMAND_KEY, Value::Nil)
}

/// Caps one text-command piece so a script cannot park unbounded strings in the Lua registry.
fn cap_text_piece(s: &str) -> String {
    let limit = BLIP_NAME_MAX_BYTES * 2;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    s[..end].to_owned()
}

/// A copy of a blip of `res`.
fn read(bridge: &Bridge, res: &str, id: &Value) -> Option<ScriptBlip> {
    let id = blip_id(id)?;
    let br = bridge.lock_recover();
    if !br.blips.get(&id).is_some_and(|owner| owner.as_ref() == res) {
        return None;
    }
    br.blip_looks.get(&id).cloned()
}

/// Adds a blip for `res`: the id, or 0 at the per-resource cap or when the queue is full.
fn add(bridge: &Bridge, res: &Arc<str>, mut blip: ScriptBlip) -> u32 {
    if !valid_coords(blip.pos) {
        return 0;
    }
    let mut guard = bridge.lock_recover();
    let br = &mut *guard;
    let count = br.blips.values().filter(|owner| **owner == *res).count();
    if count >= MAX_BLIPS_PER_RESOURCE || br.blip_ops.len() + 2 > MAX_PENDING_OPS {
        return 0;
    }
    let id = br.next_blip_id.max(1);
    br.next_blip_id = id.wrapping_add(1).max(1);
    br.blips.insert(id, Arc::clone(res));
    let live = &br.blips;
    br.blip_looks.retain(|k, _| live.contains_key(k));
    blip.id = id;
    blip.label = blips::clean_blip_name(&blip.label);
    br.blip_ops.push(BlipOp::Add {
        id,
        resource: Arc::clone(res),
        pos: blip.pos,
        label: blip.label.clone(),
        sprite: blip.sprite,
        color: blip.color,
    });
    if blip.look != BlipLook::default() {
        br.blip_ops.push(BlipOp::Put(blip.clone()));
    }
    br.blip_looks.insert(id, blip);
    id
}

fn new_blip(res: &str, pos: [f32; 3]) -> ScriptBlip {
    ScriptBlip {
        id: 0,
        resource: res.to_owned(),
        pos,
        label: String::new(),
        sprite: 0,
        color: 0,
        look: BlipLook::default(),
    }
}

/// Where a blip is now: the followed player's position for an entity blip.
fn blip_pos(br: &BridgeState, blip: &ScriptBlip) -> [f32; 3] {
    let vehicle = || {
        let net = blip.look.vehicle?;
        br.local_player
            .as_ref()?
            .vehicles
            .iter()
            .find(|v| v.net_id == net)
            .map(|v| v.pos)
    };
    blip.look
        .entity
        .and_then(|pid| br.player_positions.get(&PlayerId(pid)).copied())
        .or_else(vehicle)
        .unwrap_or(blip.pos)
}

fn set_colour(blip: &mut ScriptBlip, value: u32) {
    blip.color = value;
    blip.look.colour = Some(value);
    if let Some(rgb) = colour_rgb(value) {
        blip.look.rgb = Some(rgb);
    }
}

/// Reads one coordinate component from a vector/table by field name (`x`/`y`/`z`) or 1-based index.
fn parse_coord_field(lua: &Lua, t: &Table, name: &str, index: i64) -> mlua::Result<f64> {
    let val = match t.get::<Value>(name)? {
        Value::Nil => t.get::<Value>(index)?,
        v => v,
    };
    f64::from_lua(val, lua)
}

/// Parses either `(table_or_vector3, ...)` or `(x, y, z, ...)` and returns the coords plus remaining args.
fn parse_coords(
    lua: &Lua,
    args: MultiValue,
) -> mlua::Result<([f32; 3], std::vec::IntoIter<Value>)> {
    let mut it = args.into_vec().into_iter();
    let first = it.next().unwrap_or(Value::Nil);
    let pos = match first {
        Value::Table(t) => [
            parse_coord_field(lua, &t, "x", 1)? as f32,
            parse_coord_field(lua, &t, "y", 2)? as f32,
            parse_coord_field(lua, &t, "z", 3)? as f32,
        ],
        x_val => {
            let x = f64::from_lua(x_val, lua)?;
            let y = f64::from_lua(it.next().unwrap_or(Value::Nil), lua)?;
            let z = f64::from_lua(it.next().unwrap_or(Value::Nil), lua)?;
            [x as f32, y as f32, z as f32]
        }
    };
    Ok((pos, it))
}

/// Builds the FiveM-style `vector3` the script expects, or a `{x, y, z}` table without one.
fn vec3_value(lua: &Lua, p: [f32; 3]) -> mlua::Result<Value> {
    let (x, y, z) = (f64::from(p[0]), f64::from(p[1]), f64::from(p[2]));
    if let Ok(mlua::Value::Function(make)) = lua.globals().get::<Value>("vector3") {
        return make.call::<Value>((x, y, z));
    }
    let t = lua.create_table()?;
    t.set("x", x)?;
    t.set("y", y)?;
    t.set("z", z)?;
    Ok(Value::Table(t))
}

/// Registers the blip functions for `res`.
pub fn install(lua: &Lua, globals: &Table, res: &Arc<str>, bridge: &Bridge) -> mlua::Result<()> {
    // Creation and removal.
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "AddBlipForCoord",
            lua.create_function(move |lua, args: MultiValue| {
                let (pos, mut rest) = parse_coords(lua, args)?;
                let label = Option::<String>::from_lua(rest.next().unwrap_or(Value::Nil), lua)?;
                let sprite = Option::<Value>::from_lua(rest.next().unwrap_or(Value::Nil), lua)?;
                let colour = Option::<Value>::from_lua(rest.next().unwrap_or(Value::Nil), lua)?;
                let mut blip = new_blip(&res, pos);
                blip.label = label.unwrap_or_default();
                if let Some(s) = sprite.and_then(parse_lua_hash_u32) {
                    blip.sprite = style_for_fivem_sprite(s);
                }
                if let Some(c) = colour.and_then(parse_lua_hash_u32) {
                    set_colour(&mut blip, c);
                }
                Ok(i64::from(add(&bridge, &res, blip)))
            })?,
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "AddBlipForEntity",
            lua.create_function(move |_, entity: Value| {
                if let Some(net) = entity_vehicle(&entity) {
                    let pos = bridge
                        .lock_recover()
                        .local_player
                        .as_ref()
                        .and_then(|l| l.vehicles.iter().find(|v| v.net_id == net))
                        .map_or([0.0; 3], |v| v.pos);
                    let mut blip = new_blip(&res, pos);
                    blip.look.vehicle = Some(net);
                    return Ok(i64::from(add(&bridge, &res, blip)));
                }
                let Some(pid) = entity_player(&entity) else {
                    return Ok(0i64);
                };
                let pos = bridge
                    .lock_recover()
                    .player_positions
                    .get(&PlayerId(pid))
                    .copied()
                    .unwrap_or([0.0; 3]);
                let mut blip = new_blip(&res, pos);
                blip.look.entity = Some(pid);
                Ok(i64::from(add(&bridge, &res, blip)))
            })?,
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "AddBlipForRadius",
            lua.create_function(move |lua, args: MultiValue| {
                let (pos, mut rest) = parse_coords(lua, args)?;
                let radius = f64::from_lua(rest.next().unwrap_or(Value::Nil), lua)?;
                let Some(radius) = clamp_radius(radius) else {
                    return Ok(0i64);
                };
                let mut blip = new_blip(&res, pos);
                blip.look.radius = Some(radius);
                Ok(i64::from(add(&bridge, &res, blip)))
            })?,
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "RemoveBlip",
            lua.create_function(move |_, id: Value| {
                let Some(id) = blip_id(&id) else {
                    return Ok(false);
                };
                let mut br = bridge.lock_recover();
                if !br.blips.get(&id).is_some_and(|owner| *owner == res) {
                    return Ok(false);
                }
                br.blips.remove(&id);
                br.blip_looks.remove(&id);
                if br.blip_ops.len() < MAX_PENDING_OPS {
                    br.blip_ops.push(BlipOp::Remove {
                        resource: Arc::clone(&res),
                        id,
                    });
                }
                Ok(true)
            })?,
        )?;
    }
    {
        let bridge = bridge.clone();
        globals.set(
            "DoesBlipExist",
            lua.create_function(move |_, id: Value| {
                Ok(blip_id(&id).is_some_and(|id| bridge.lock_recover().blips.contains_key(&id)))
            })?,
        )?;
    }

    // Setters. Each answers `true` when the blip is this resource's.
    let setter = |name: &str,
                  f: Box<dyn Fn(&mut ScriptBlip, &Value, &Value) -> bool + Send + 'static>|
     -> mlua::Result<()> {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            name,
            lua.create_function(move |_, (id, a, b): (Value, Value, Value)| {
                Ok(edit(&bridge, &res, &id, |blip| f(blip, &a, &b)))
            })?,
        )
    };
    setter(
        "SetBlipSprite",
        Box::new(|blip, v, _| match parse_lua_hash_u32(v.clone()) {
            Some(s) => {
                blip.sprite = style_for_fivem_sprite(s);
                true
            }
            None => false,
        }),
    )?;
    setter(
        "SetBlipSpriteRaw",
        Box::new(|blip, v, _| match parse_lua_hash_u32(v.clone()) {
            Some(s) => {
                blip.sprite = s;
                true
            }
            None => false,
        }),
    )?;
    for name in ["SetBlipColour", "SetBlipColor"] {
        setter(
            name,
            Box::new(
                |blip, v, _| match whole(v).and_then(|n| u32::try_from(n).ok()) {
                    Some(c) => {
                        set_colour(blip, c);
                        true
                    }
                    None => false,
                },
            ),
        )?;
    }
    setter(
        "SetBlipScale",
        Box::new(|blip, v, _| match v {
            Value::Integer(i) => {
                blip.look.scale = clamp_scale(*i as f64);
                true
            }
            Value::Number(n) => match clamp_scale(*n) {
                Some(s) => {
                    blip.look.scale = Some(s);
                    true
                }
                None => false,
            },
            _ => false,
        }),
    )?;
    setter(
        "SetBlipAsShortRange",
        Box::new(|blip, v, _| {
            blip.look.short_range = truthy(v);
            true
        }),
    )?;
    setter(
        "SetBlipDisplay",
        Box::new(
            |blip, v, _| match whole(v).and_then(|n| u8::try_from(n).ok()) {
                Some(mode) => {
                    blip.look.display = Some(mode);
                    true
                }
                None => false,
            },
        ),
    )?;
    setter(
        "SetBlipCategory",
        Box::new(
            |blip, v, _| match whole(v).and_then(|n| u8::try_from(n).ok()) {
                Some(cat) => {
                    blip.look.category = Some(cat);
                    true
                }
                None => false,
            },
        ),
    )?;
    setter(
        "SetBlipAlpha",
        Box::new(|blip, v, _| match whole(v) {
            Some(a) => {
                blip.look.alpha = Some(a.clamp(0, 255) as u8);
                true
            }
            None => false,
        }),
    )?;
    setter(
        "SetBlipRoute",
        Box::new(|blip, v, _| {
            blip.look.route = truthy(v);
            true
        }),
    )?;
    for name in ["SetBlipRouteColour", "SetBlipRouteColor"] {
        setter(
            name,
            Box::new(
                |blip, v, _| match whole(v).and_then(|n| u32::try_from(n).ok()) {
                    Some(c) => {
                        blip.look.route_colour = Some(c);
                        true
                    }
                    None => false,
                },
            ),
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "SetBlipCoords",
            lua.create_function(move |lua, (id, args): (Value, MultiValue)| {
                let (pos, _) = parse_coords(lua, args)?;
                if !valid_coords(pos) {
                    return Ok(false);
                }
                Ok(edit(&bridge, &res, &id, |blip| {
                    blip.pos = pos;
                    // A blip given a place stops following its entity or vehicle.
                    blip.look.entity = None;
                    blip.look.vehicle = None;
                    true
                }))
            })?,
        )?;
    }

    // Getters.
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "GetBlipCoords",
            lua.create_function(move |lua, id: Value| {
                let pos = read(&bridge, &res, &id).map(|blip| {
                    let br = bridge.lock_recover();
                    blip_pos(&br, &blip)
                });
                vec3_value(lua, pos.unwrap_or([0.0; 3]))
            })?,
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "GetBlipSprite",
            lua.create_function(move |_, id: Value| {
                Ok(read(&bridge, &res, &id).map_or(0i64, |b| {
                    i64::from(fivem_sprite_for_style(b.sprite).unwrap_or(b.sprite))
                }))
            })?,
        )?;
    }
    for name in ["GetBlipColour", "GetBlipColor"] {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            name,
            lua.create_function(move |_, id: Value| {
                Ok(read(&bridge, &res, &id).map_or(0i64, |b| i64::from(b.color)))
            })?,
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "GetBlipAlpha",
            lua.create_function(move |_, id: Value| {
                Ok(read(&bridge, &res, &id)
                    .map_or(0i64, |b| i64::from(b.look.alpha.unwrap_or(255))))
            })?,
        )?;
    }

    // The name text command.
    globals.set(
        "BeginTextCommandSetBlipName",
        lua.create_function(|lua, entry: Option<String>| {
            let cmd = lua.create_table()?;
            cmd.set("entry", cap_text_piece(entry.as_deref().unwrap_or("")))?;
            cmd.set("parts", lua.create_table()?)?;
            lua.set_named_registry_value(TEXT_COMMAND_KEY, cmd)
        })?,
    )?;
    for name in [
        "AddTextComponentString",
        "AddTextComponentSubstringPlayerName",
        "AddTextComponentSubstringPlainText",
    ] {
        globals.set(
            name,
            lua.create_function(|lua, text: Value| {
                push_name_part(lua, &text)?;
                Ok(())
            })?,
        )?;
    }
    {
        let (res, bridge) = (Arc::clone(res), bridge.clone());
        globals.set(
            "EndTextCommandSetBlipName",
            lua.create_function(move |lua, id: Value| {
                let cmd = lua.named_registry_value::<Value>(TEXT_COMMAND_KEY)?;
                lua.set_named_registry_value(TEXT_COMMAND_KEY, Value::Nil)?;
                let Value::Table(cmd) = cmd else {
                    return Ok(false);
                };
                let entry: Option<String> = cmd.get("entry")?;
                let mut name = BlipNameBuilder::begin(entry.as_deref().unwrap_or(""));
                let parts: Table = cmd.get("parts")?;
                for part in parts.sequence_values::<String>() {
                    name.push(&part?);
                }
                let label = name.finish();
                Ok(edit(&bridge, &res, &id, |blip| {
                    blip.label = label;
                    true
                }))
            })?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_positive_whole_numbers() {
        assert_eq!(blip_id(&Value::Integer(7)), Some(7));
        assert_eq!(blip_id(&Value::Number(7.0)), Some(7));
        assert_eq!(blip_id(&Value::Number(7.5)), None);
        assert_eq!(blip_id(&Value::Integer(0)), None);
        assert_eq!(blip_id(&Value::Integer(-3)), None);
        assert_eq!(blip_id(&Value::Nil), None);
        assert_eq!(entity_player(&Value::Integer(70_000)), None);
        assert_eq!(entity_player(&Value::Integer(12)), Some(12));
    }
}
