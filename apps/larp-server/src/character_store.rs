//! RP-locked character persistence (`characters.json`) keyed by verified Ed25519 `cta:` ID.
//!
//! Rules enforced strictly server-side:
//! 1. Each Ed25519 `cta:` identity may create a character **once**; once created, it is
//!    permanently locked (first name, last name, and base `ped_model` can never be replaced).
//! 2. Subsequent appearance edits are **rejected** unless the server verifies the player's
//!    current position is inside a registered [`ShopZone`] matching the requested [`ShopKind`]:
//!    - [`ShopKind::Clothing`] zones allow editing top/pants/shoes/accessories only.
//!    - [`ShopKind::Barber`] zones allow editing hair style/color and beard style only.
//! 3. All accepted creations and shop edits are persisted atomically to `characters.json`
//!    (when configured) and replicated across peers via State Bag key [`CHARACTER_BAG_KEY`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use larp_mp_proto::{
    CharacterAppearance, CharacterCreateRequest, CharacterResult, ShopAppearanceRequest, ShopKind,
    ShopZone,
};

/// Replicated player State Bag key storing the player's RP character appearance JSON.
pub const CHARACTER_BAG_KEY: &str = "character:appearance";

/// Maximum character first/last name length in bytes.
const MAX_NAME_LEN: usize = 32;

/// Stored persistent record for a single Ed25519 `cta:` identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CharacterRecord {
    pub cta_id: String,
    pub locked: bool,
    pub appearance: CharacterAppearance,
}

/// Default Downtown, Midtown, and Westside clothing and barber shop zones.
pub fn default_shop_zones() -> Vec<ShopZone> {
    vec![
        // Downtown spawn area (spawn ~[-5361, 3481, 66.8]; both zones 28-30 m away, non-overlapping).
        ShopZone {
            id: "downtown_clothing_1".to_owned(),
            name: "Downtown Boutique".to_owned(),
            kind: ShopKind::Clothing,
            pos: [-5333.0, 3481.0, 66.8],
            radius: 12.0,
        },
        ShopZone {
            id: "harbor_barber_1".to_owned(),
            name: "Harbor Barber".to_owned(),
            kind: ShopKind::Barber,
            pos: [-5361.0, 3451.0, 66.5],
            radius: 12.0,
        },
        ShopZone {
            id: "midtown_clothing_1".to_owned(),
            name: "Midtown Boutique".to_owned(),
            kind: ShopKind::Clothing,
            pos: [125.0, -220.0, 54.0],
            radius: 15.0,
        },
        ShopZone {
            id: "westside_clothing_1".to_owned(),
            name: "Westside Outfitters".to_owned(),
            kind: ShopKind::Clothing,
            pos: [-1190.0, -770.0, 17.0],
            radius: 15.0,
        },
        ShopZone {
            id: "midtown_barber_1".to_owned(),
            name: "Midtown Barber".to_owned(),
            kind: ShopKind::Barber,
            pos: [-815.0, -184.0, 37.5],
            radius: 12.0,
        },
        ShopZone {
            id: "westside_barber_1".to_owned(),
            name: "Westside Hair & Beard".to_owned(),
            kind: ShopKind::Barber,
            pos: [136.0, -1708.0, 29.3],
            radius: 12.0,
        },
    ]
}

/// Server-authoritative RP character store with JSON persistence and ShopZone gating.
pub struct CharacterStore {
    records: BTreeMap<String, CharacterRecord>,
    shop_zones: Vec<ShopZone>,
    path: Option<PathBuf>,
}

impl Default for CharacterStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CharacterStore {
    pub fn new() -> Self {
        Self {
            records: BTreeMap::new(),
            shop_zones: default_shop_zones(),
            path: None,
        }
    }

    /// Loads `characters.json` from `path` (or initializes empty store if file does not exist).
    pub fn load_or_empty(path: &Path) -> Self {
        let mut store = Self {
            records: BTreeMap::new(),
            shop_zones: default_shop_zones(),
            path: Some(path.to_path_buf()),
        };
        if let Ok(text) = fs::read_to_string(path) {
            for rec in parse_characters_json(&text) {
                store.records.insert(rec.cta_id.clone(), rec);
            }
        }
        store
    }

    /// Initializes a store from pre-loaded records (e.g. from SQLite WAL) without sync JSON writes.
    pub fn from_records(records: Vec<CharacterRecord>) -> Self {
        let mut map = BTreeMap::new();
        for rec in records {
            map.insert(normalize_id(&rec.cta_id), rec);
        }
        Self {
            records: map,
            shop_zones: default_shop_zones(),
            path: None,
        }
    }

    /// Iterates over all stored character records.
    pub fn records(&self) -> impl Iterator<Item = &CharacterRecord> {
        self.records.values()
    }

    /// Disables synchronous `characters.json` writes when off-tick SQLite WAL owns persistence.
    pub fn disable_json_writes(&mut self) {
        self.path = None;
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn shop_zones(&self) -> &[ShopZone] {
        &self.shop_zones
    }

    pub fn register_shop_zone(&mut self, zone: ShopZone) {
        if let Some(existing) = self.shop_zones.iter_mut().find(|z| z.id == zone.id) {
            *existing = zone;
        } else {
            self.shop_zones.push(zone);
        }
    }

    pub fn get(&self, cta_id: &str) -> Option<&CharacterRecord> {
        let key = normalize_id(cta_id);
        self.records.get(&key)
    }

    /// One-time character creation for `cta_id`. Permanently locked once accepted!
    pub fn create_character(
        &mut self,
        cta_id: &str,
        req: &CharacterCreateRequest,
    ) -> CharacterResult {
        let key = normalize_id(cta_id);
        if let Some(existing) = self.records.get(&key) {
            return CharacterResult {
                accepted: false,
                locked: true,
                appearance: Some(existing.appearance.clone()),
                reason: "character is permanently locked after first creation".to_owned(),
            };
        }

        let first = req.appearance.first_name.trim();
        let last = req.appearance.last_name.trim();
        if first.is_empty() || last.is_empty() {
            return CharacterResult {
                accepted: false,
                locked: false,
                appearance: None,
                reason: "first_name and last_name are required".to_owned(),
            };
        }
        if first.len() > MAX_NAME_LEN || last.len() > MAX_NAME_LEN {
            return CharacterResult {
                accepted: false,
                locked: false,
                appearance: None,
                reason: "character name exceeds 32 bytes".to_owned(),
            };
        }
        if req.appearance.ped_model == 0 {
            return CharacterResult {
                accepted: false,
                locked: false,
                appearance: None,
                reason: "valid ped_model hash is required".to_owned(),
            };
        }

        let mut appearance = req.appearance.clone();
        appearance.first_name = first.to_owned();
        appearance.last_name = last.to_owned();

        let record = CharacterRecord {
            cta_id: key.clone(),
            locked: true,
            appearance: appearance.clone(),
        };
        self.records.insert(key, record);
        if let Err(err) = self.save() {
            tracing::warn!(%err, "failed to persist characters.json after create");
        }

        CharacterResult {
            accepted: true,
            locked: true,
            appearance: Some(appearance),
            reason: "character created and permanently locked".to_owned(),
        }
    }

    /// Applies a shop-gated clothing or barber edit after verifying the player's server-side
    /// position is inside a registered [`ShopZone`] matching `req.kind`.
    pub fn apply_shop_appearance(
        &mut self,
        cta_id: &str,
        player_pos: [f32; 3],
        req: &ShopAppearanceRequest,
    ) -> CharacterResult {
        let key = normalize_id(cta_id);
        let Some(existing_snapshot) = self.records.get(&key).map(|r| r.appearance.clone()) else {
            return CharacterResult {
                accepted: false,
                locked: false,
                appearance: None,
                reason: "character must be created before visiting a shop".to_owned(),
            };
        };

        if player_pos.iter().any(|v| !v.is_finite()) {
            return CharacterResult {
                accepted: false,
                locked: true,
                appearance: Some(existing_snapshot),
                reason: "invalid player coordinates".to_owned(),
            };
        }

        let zone = if !req.shop_id.trim().is_empty() {
            self.shop_zones
                .iter()
                .find(|z| z.id.eq_ignore_ascii_case(req.shop_id.trim()))
        } else {
            self.shop_zones
                .iter()
                .find(|z| z.kind == req.kind && dist_3d(player_pos, z.pos) <= z.radius)
        };

        let Some(zone) = zone else {
            return CharacterResult {
                accepted: false,
                locked: true,
                appearance: Some(existing_snapshot),
                reason: "not inside a registered shop zone".to_owned(),
            };
        };

        if zone.kind != req.kind {
            return CharacterResult {
                accepted: false,
                locked: true,
                appearance: Some(existing_snapshot),
                reason: format!(
                    "shop '{}' is a {} shop, not a {} shop",
                    zone.id,
                    zone.kind.as_str(),
                    req.kind.as_str()
                ),
            };
        }

        let d = dist_3d(player_pos, zone.pos);
        if d > zone.radius {
            return CharacterResult {
                accepted: false,
                locked: true,
                appearance: Some(existing_snapshot),
                reason: format!(
                    "player is {:.1} m outside shop '{}' (radius {:.1} m)",
                    d, zone.id, zone.radius
                ),
            };
        }

        let has_barber_edits =
            req.hair_style.is_some() || req.hair_color.is_some() || req.beard_style.is_some();
        let has_clothing_edits = req.top_drawable.is_some()
            || req.top_texture.is_some()
            || req.pants_drawable.is_some()
            || req.pants_texture.is_some()
            || req.shoes_drawable.is_some()
            || req.shoes_texture.is_some()
            || req.accessories_drawable.is_some()
            || req.accessories_texture.is_some();

        match req.kind {
            ShopKind::Clothing if has_barber_edits => {
                return CharacterResult {
                    accepted: false,
                    locked: true,
                    appearance: Some(existing_snapshot),
                    reason: "hair/beard changes are only allowed at a barber shop".to_owned(),
                };
            }
            ShopKind::Barber if has_clothing_edits => {
                return CharacterResult {
                    accepted: false,
                    locked: true,
                    appearance: Some(existing_snapshot),
                    reason: "clothing changes are only allowed at a clothing shop".to_owned(),
                };
            }
            _ => {}
        }

        let Some(rec) = self.records.get_mut(&key) else {
            return CharacterResult {
                accepted: false,
                locked: false,
                appearance: None,
                reason: "create a character before visiting a shop".to_owned(),
            };
        };
        match req.kind {
            ShopKind::Clothing => {
                if let Some(v) = req.top_drawable {
                    rec.appearance.top_drawable = v;
                }
                if let Some(v) = req.top_texture {
                    rec.appearance.top_texture = v;
                }
                if let Some(v) = req.pants_drawable {
                    rec.appearance.pants_drawable = v;
                }
                if let Some(v) = req.pants_texture {
                    rec.appearance.pants_texture = v;
                }
                if let Some(v) = req.shoes_drawable {
                    rec.appearance.shoes_drawable = v;
                }
                if let Some(v) = req.shoes_texture {
                    rec.appearance.shoes_texture = v;
                }
                if let Some(v) = req.accessories_drawable {
                    rec.appearance.accessories_drawable = v;
                }
                if let Some(v) = req.accessories_texture {
                    rec.appearance.accessories_texture = v;
                }
            }
            ShopKind::Barber => {
                if let Some(v) = req.hair_style {
                    rec.appearance.hair_style = v;
                }
                if let Some(v) = req.hair_color {
                    rec.appearance.hair_color = v;
                }
                if let Some(v) = req.beard_style {
                    rec.appearance.beard_style = v;
                }
            }
        }
        let updated = rec.appearance.clone();
        if let Err(err) = self.save() {
            tracing::warn!(%err, "failed to persist characters.json after shop edit");
        }

        CharacterResult {
            accepted: true,
            locked: true,
            appearance: Some(updated),
            reason: format!("appearance updated at {}", zone.name),
        }
    }

    /// Saves all characters atomically to `characters.json` when a persistence path is configured.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = self.to_json();
        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, json)?;
        match fs::rename(&tmp_path, path) {
            Ok(()) => Ok(()),
            Err(err) if cfg!(windows) && path.exists() => {
                fs::remove_file(path).map_err(|_| err)?;
                fs::rename(&tmp_path, path)
            }
            Err(err) => Err(err),
        }
    }

    /// Serializes all character records as human-readable JSON (zero external JSON crate needed).
    pub fn to_json(&self) -> String {
        let mut out = String::from("[\n");
        for (idx, rec) in self.records.values().enumerate() {
            if idx > 0 {
                out.push_str(",\n");
            }
            let a = &rec.appearance;
            out.push_str(&format!(
                concat!(
                    "  {{\n",
                    "    \"cta_id\": \"{}\",\n",
                    "    \"locked\": {},\n",
                    "    \"first_name\": \"{}\",\n",
                    "    \"last_name\": \"{}\",\n",
                    "    \"ped_model\": {},\n",
                    "    \"hair_style\": {},\n",
                    "    \"hair_color\": {},\n",
                    "    \"beard_style\": {},\n",
                    "    \"top_drawable\": {},\n",
                    "    \"top_texture\": {},\n",
                    "    \"pants_drawable\": {},\n",
                    "    \"pants_texture\": {},\n",
                    "    \"shoes_drawable\": {},\n",
                    "    \"shoes_texture\": {},\n",
                    "    \"accessories_drawable\": {},\n",
                    "    \"accessories_texture\": {}\n",
                    "  }}"
                ),
                escape_json(&rec.cta_id),
                rec.locked,
                escape_json(&a.first_name),
                escape_json(&a.last_name),
                a.ped_model,
                a.hair_style,
                a.hair_color,
                a.beard_style,
                a.top_drawable,
                a.top_texture,
                a.pants_drawable,
                a.pants_texture,
                a.shoes_drawable,
                a.shoes_texture,
                a.accessories_drawable,
                a.accessories_texture,
            ));
        }
        out.push_str("\n]\n");
        out
    }
}

fn normalize_id(cta_id: &str) -> String {
    cta_id.trim().to_ascii_lowercase()
}

#[inline]
fn dist_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_characters_json(text: &str) -> Vec<CharacterRecord> {
    let mut out = Vec::new();
    let mut in_obj = false;
    let mut cur_id = String::new();
    let mut cur_locked = true;
    let mut cur_app = CharacterAppearance::default();

    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('{') {
            in_obj = true;
            cur_id.clear();
            cur_locked = true;
            cur_app = CharacterAppearance::default();
            continue;
        }
        if line.starts_with('}') {
            if in_obj && !cur_id.is_empty() {
                out.push(CharacterRecord {
                    cta_id: normalize_id(&cur_id),
                    locked: cur_locked,
                    appearance: cur_app.clone(),
                });
            }
            in_obj = false;
            continue;
        }
        if !in_obj {
            continue;
        }
        let line = line.trim_end_matches(',');
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = unquote_json(k.trim());
        let val = v.trim();
        match key.as_str() {
            "cta_id" => cur_id = unquote_json(val),
            "locked" => cur_locked = val == "true",
            "first_name" => cur_app.first_name = unquote_json(val),
            "last_name" => cur_app.last_name = unquote_json(val),
            "ped_model" => {
                if let Ok(n) = val.parse::<u64>() {
                    cur_app.ped_model = n;
                }
            }
            "hair_style" => {
                if let Ok(n) = val.parse::<u16>() {
                    cur_app.hair_style = n;
                }
            }
            "hair_color" => {
                if let Ok(n) = val.parse::<u8>() {
                    cur_app.hair_color = n;
                }
            }
            "beard_style" => {
                if let Ok(n) = val.parse::<u16>() {
                    cur_app.beard_style = n;
                }
            }
            "top_drawable" => {
                if let Ok(n) = val.parse::<u16>() {
                    cur_app.top_drawable = n;
                }
            }
            "top_texture" => {
                if let Ok(n) = val.parse::<u8>() {
                    cur_app.top_texture = n;
                }
            }
            "pants_drawable" => {
                if let Ok(n) = val.parse::<u16>() {
                    cur_app.pants_drawable = n;
                }
            }
            "pants_texture" => {
                if let Ok(n) = val.parse::<u8>() {
                    cur_app.pants_texture = n;
                }
            }
            "shoes_drawable" => {
                if let Ok(n) = val.parse::<u16>() {
                    cur_app.shoes_drawable = n;
                }
            }
            "shoes_texture" => {
                if let Ok(n) = val.parse::<u8>() {
                    cur_app.shoes_texture = n;
                }
            }
            "accessories_drawable" => {
                if let Ok(n) = val.parse::<u16>() {
                    cur_app.accessories_drawable = n;
                }
            }
            "accessories_texture" => {
                if let Ok(n) = val.parse::<u8>() {
                    cur_app.accessories_texture = n;
                }
            }
            _ => {}
        }
    }
    out
}

fn unquote_json(s: &str) -> String {
    let trimmed = s.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        unescape_json(inner)
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_lock_and_shop_zone_gating() {
        let mut store = CharacterStore::new();
        let cta = "cta:0123456789abcdef0123456789abcdef";
        let create = CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Alex".to_owned(),
                last_name: "Rivera".to_owned(),
                ped_model: 0x0000_0000_0000_1001,
                hair_style: 3,
                hair_color: 1,
                beard_style: 0,
                top_drawable: 10,
                top_texture: 2,
                pants_drawable: 5,
                pants_texture: 0,
                shoes_drawable: 4,
                shoes_texture: 1,
                accessories_drawable: 0,
                accessories_texture: 0,
            },
        };

        // 1. First creation succeeds & locks permanently.
        let r1 = store.create_character(cta, &create);
        assert!(r1.accepted && r1.locked);

        // 2. Second creation is rejected!
        let r2 = store.create_character(cta, &create);
        assert!(!r2.accepted && r2.locked);

        // 3. Clothing edit outside any shop is rejected!
        let mut cloth = ShopAppearanceRequest::clothing("midtown_clothing_1");
        cloth.top_drawable = Some(42);
        let r3 = store.apply_shop_appearance(cta, [0.0, 0.0, 0.0], &cloth);
        assert!(!r3.accepted);

        // 4. Clothing edit inside midtown_clothing_1 succeeds!
        let r4 = store.apply_shop_appearance(cta, [126.0, -219.0, 54.0], &cloth);
        assert!(r4.accepted);
        assert_eq!(r4.appearance.as_ref().unwrap().top_drawable, 42);

        // 5. Hair edit inside clothing shop is rejected!
        let mut bad_barber = ShopAppearanceRequest::barber("midtown_clothing_1");
        bad_barber.hair_style = Some(9);
        let r5 = store.apply_shop_appearance(cta, [126.0, -219.0, 54.0], &bad_barber);
        assert!(!r5.accepted);

        // 6. Hair edit inside midtown_barber_1 succeeds!
        let mut good_barber = ShopAppearanceRequest::barber("midtown_barber_1");
        good_barber.hair_style = Some(9);
        good_barber.hair_color = Some(4);
        let r6 = store.apply_shop_appearance(cta, [-814.0, -183.0, 37.5], &good_barber);
        assert!(r6.accepted);
        let app = r6.appearance.unwrap();
        assert_eq!(app.hair_style, 9);
        assert_eq!(app.hair_color, 4);
        assert_eq!(app.first_name, "Alex");

        // 7. JSON round-trip preserves everything.
        let parsed = parse_characters_json(&store.to_json());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].appearance, app);
    }

    #[test]
    fn downtown_spawn_shop_zones_are_nearby_and_gated() {
        let spawn = [-5361.0_f32, 3481.0, 66.8];
        let mut store = CharacterStore::new();

        let clothing = store
            .shop_zones()
            .iter()
            .find(|z| z.id == "downtown_clothing_1")
            .expect("downtown_clothing_1 default zone missing")
            .clone();
        let barber = store
            .shop_zones()
            .iter()
            .find(|z| z.id == "harbor_barber_1")
            .expect("harbor_barber_1 default zone missing")
            .clone();

        assert_eq!(clothing.kind, ShopKind::Clothing);
        assert_eq!(clothing.name, "Downtown Boutique");
        assert_eq!(barber.kind, ShopKind::Barber);
        assert_eq!(barber.name, "Harbor Barber");

        let d_cloth = dist_3d(spawn, clothing.pos);
        let d_barber = dist_3d(spawn, barber.pos);
        assert!(
            (25.0..=40.0).contains(&d_cloth) && d_cloth > clothing.radius,
            "clothing shop should be 25-40 m from spawn and outside spawn radius (got {d_cloth:.1} m)"
        );
        assert!(
            (25.0..=40.0).contains(&d_barber) && d_barber > barber.radius,
            "barber shop should be 25-40 m from spawn and outside spawn radius (got {d_barber:.1} m)"
        );
        assert!(
            dist_3d(clothing.pos, barber.pos) > clothing.radius + barber.radius,
            "clothing and barber shop zones must not overlap"
        );

        let cta = "cta:abcdef0123456789abcdef0123456789";
        let create = CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Sam".to_owned(),
                last_name: "Morgan".to_owned(),
                ped_model: 0x0000_0000_0000_1002,
                ..CharacterAppearance::default()
            },
        };
        assert!(store.create_character(cta, &create).accepted);

        // At spawn (outside shops), edits must be rejected.
        let mut cloth_req = ShopAppearanceRequest::clothing("");
        cloth_req.top_drawable = Some(7);
        assert!(!store.apply_shop_appearance(cta, spawn, &cloth_req).accepted);

        // Inside Downtown Boutique: clothing accepted, barber rejected.
        let res = store.apply_shop_appearance(cta, clothing.pos, &cloth_req);
        assert!(res.accepted);
        assert_eq!(res.appearance.as_ref().unwrap().top_drawable, 7);

        let mut barber_req = ShopAppearanceRequest::barber("");
        barber_req.hair_style = Some(5);
        assert!(
            !store
                .apply_shop_appearance(cta, clothing.pos, &barber_req)
                .accepted
        );

        // Inside Harbor Barber: barber accepted, clothing rejected.
        let res = store.apply_shop_appearance(cta, barber.pos, &barber_req);
        assert!(res.accepted);
        assert_eq!(res.appearance.as_ref().unwrap().hair_style, 5);
        assert!(
            !store
                .apply_shop_appearance(cta, barber.pos, &cloth_req)
                .accepted
        );
    }

    #[test]
    fn windows_consecutive_character_saves_succeed() {
        let tmp = std::env::temp_dir().join(format!(
            "larp_chars_save_twice_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);
        let mut store = CharacterStore::load_or_empty(&tmp);
        let cta = "cta:22223333444455556666777788889999";
        let req = CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Alex".to_owned(),
                last_name: "Rivera".to_owned(),
                ped_model: 0x1234_5678,
                ..CharacterAppearance::default()
            },
        };
        assert!(store.create_character(cta, &req).accepted);
        store.save().expect("first save");
        store.save().expect("second consecutive save over existing file must succeed on Windows");

        let reloaded = CharacterStore::load_or_empty(&tmp);
        assert!(reloaded.get(cta).is_some());
        let _ = fs::remove_file(&tmp);
    }
}
