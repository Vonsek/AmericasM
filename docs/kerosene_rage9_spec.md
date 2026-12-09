# RAGE9 Model Hashing, MetaPed Wardrobe, Looks & Body-Shape Specification

> **Clean-Room Provenance & License:** Derived strictly from MIT-licensed [`ACDevkit/Kerosene`](https://github.com/ACDevkit/Kerosene) (`src/util.cpp`, `src/game.cpp`, `src/metaped.cpp`, `src/wardrobe.cpp`, `src/wardrobe_catalog.inc`, `src/looks.cpp`, `src/vehicles.cpp`, `src/models.cpp`, `src/models_default.inc`, `src/bodyshape.cpp`, `tools/re/jo.py`) and independently verified against `K:\Leonardo\game\game_scarlett_master.exe` (PE timestamp `1794606036`, `SizeOfImage = 0x0B06D000`) and `K:\AmericasM-v3\americasm-signatures.toml`. No GPL repositories were read. Full MIT notice is recorded in [THIRD_PARTY_NOTICES.md](file:///K:/AmericasM-v3/THIRD_PARTY_NOTICES.md).

---

## 1. Exact RAGE9 Hashing Formulas & Verified Vehicle Keys

### 1.1 64-Bit Model Key Formula (`MurmurHash3_x64_128`, low 64 bits)

RAGE9 identifies vehicle and ped models by a **64-bit key** computed as the **low 64 bits (`h1`) of `MurmurHash3_x64_128(name.lower().encode("ascii"), seed=0)`**.

- **Input normalization:** ASCII lowercase (`'A'..'Z'` → `'a'..'z'`), UTF-8/ASCII bytes, no NUL terminator.
- **Constants:** `c1 = 0x87c37b91114253d5`, `c2 = 0x4cf5ad432745937f`, initial state `h1 = 0, h2 = 0`.
- **Body (16-byte little-endian blocks):**
  ```rust
  k1 = k1.wrapping_mul(c1).rotate_left(31).wrapping_mul(c2);
  h1 ^= k1;
  h1 = h1.rotate_left(27).wrapping_add(h2).wrapping_mul(5).wrapping_add(0x52dce729);

  k2 = k2.wrapping_mul(c2).rotate_left(33).wrapping_mul(c1);
  h2 ^= k2;
  h2 = h2.rotate_left(31).wrapping_add(h1).wrapping_mul(5).wrapping_add(0x38495ab5);
  ```
- **Tail (`len & 15` bytes):** Standard little-endian byte accumulation into `k2` (bytes 8..14, mixed with `c2`, `rotl 33`, `c1`, XOR `h2`) and `k1` (bytes 0..7, mixed with `c1`, `rotl 31`, `c2`, XOR `h1`).
- **Finalization:**
  ```rust
  h1 ^= len as u64;
  h2 ^= len as u64;
  h1 = h1.wrapping_add(h2);
  h2 = h2.wrapping_add(h1);
  h1 = fmix64(h1);
  h2 = fmix64(h2);
  let model_key: u64 = h1.wrapping_add(h2); // low 64 bits
  ```
  where `fmix64(k)` applies `k ^= k >> 33; k *= 0xff51afd7ed558ccd; k ^= k >> 33; k *= 0xc4ceb9fe1a85ec53; k ^= k >> 33`.

### 1.2 32-Bit Hash Formula (`joaat`)

MetaPed category names, wardrobe item IDs, persistent-character hashes, and loadout names use standard **lowercase 32-bit Jenkins One-At-A-Time (`joaat`)**:

```python
def joaat(s: str) -> int:
    h = 0
    for c in s.lower().encode("ascii"):
        h = (h + c) & 0xFFFFFFFF
        h = (h + (h << 10)) & 0xFFFFFFFF
        h ^= h >> 6
    h = (h + (h << 3)) & 0xFFFFFFFF
    h ^= h >> 11
    h = (h + (h << 15)) & 0xFFFFFFFF
    return h
```

### 1.3 Formula Verification Anchors

| Model Name | Computed 64-bit Model Key | Kerosene Reference | Status |
| :--- | :--- | :--- | :--- |
| `coquette4` | `0x96F79E5E3405B7E9` | `0x96F79E5E3405B7E9` | **Exact Match** |
| `tempesta` | `0xC5DFEB180225A12A` | `0xC5DFEB180225A12A` | **Exact Match** |
| `buffalo` | `0x4A107770FE63D53A` | `0x4A107770FE63D53A` | **Exact Match** |
| `granger3600lx` | `0xEAA63C6E490A96D5` | `0xEAA63C6E490A96D5` | **Exact Match** |
| `stockade` | `0xBD6121AD56729DC4` | `0xBD6121AD56729DC4` | **Exact Match** |
| `stanierg2` | `0xBF0A70C52349C98F` | `0xBF0A70C52349C98F` | **Exact Match** |
| `buffalo6` | `0x006FB8715D528CAE` | `0x006FB8715D528CAE` | **Exact Match** |
| `player_story000_00` | `0x6B13B6B43F959856` | `0x6B13B6B43F959856` | **Exact Match** |

### 1.4 Verified 64-Bit Hashes for 14 Real Vehicles (12 Core + 2 Police Cruisers)

| # | Model Name | Class | 64-Bit Model Key (`MurmurHash3_x64_128` lo) | 32-Bit `joaat` | Notable Presets (optional) |
| :-: | :--- | :--- | :--- | :--- | :--- |
| 1 | `cheetah2` | Sports Classics | `0xA7F6AF9F0637077C` | `0x0D4E5F4D` | — |
| 2 | `infernus2` | Sports Classics | `0x541613F9417C82BA` | `0xAC33179C` | — |
| 3 | `sultan` | Coupes & Sedans | `0x17E47FD641C94862` | `0x39DA2754` | — |
| 4 | `buffalo` | Coupes & Sedans | `0x4A107770FE63D53A` | `0xEDD516C6` | Police Classic: `0x1FD2CC6C` |
| 5 | `granger3600lx` | SUVs & Pickups | `0xEAA63C6E490A96D5` | `0x1677CBB9` | Coast Guard: `0x09BB8533` |
| 6 | `comet7` | Sports | `0xF061C09618DF81F2` | `0x440851D8` | — |
| 7 | `sanchez` | Motorcycles | `0x10D323D555AC74DB` | `0x2EF89E46` | — |
| 8 | `coquette4` | Sports / Super | `0x96F79E5E3405B7E9` | `0x98F65A5E` | Police: `0x5E3E0034`; Wrapped: `0x5D4BA9DE, 0x2ADF61F5` |
| 9 | `tempesta` | Super | `0xC5DFEB180225A12A` | `0x1044926F` | Police: `0xAA5C6802`; Black: `0x691E2C3B` |
| 10 | `dominator9` | Muscle | `0x72D7BF7ED381CA0C` | `0xE5B3ACA1` | — |
| 11 | `ambulance` | Emergency | `0x3B0670BEA7102573` | `0x45D56ADA` | — |
| 12 | `stockade` | Emergency | `0xBD6121AD56729DC4` | `0x6827CF72` | Gruppe Sechs: `0x526BC3A0` |
| 13 | `stanierg2` | Police Cruiser | `0xBF0A70C52349C98F` | `0x33F2DEA5` | Police: `0x8BDE041C, 0x2CA274DE, 0x7F8AE636, 0xD75192A7` |
| 14 | `buffalo6` | Police Cruiser | `0x006FB8715D528CAE` | `0x36F2D2CF` | Police: `0x845C4327, 0x84F29776, 0x6FCFC207` |

---

## 2. RAGE9 MetaPed Wardrobe, Looks & Body-Shape/Face-Morph Pipelines

### 2.1 Equipping a Single Clothing / Hair / Cosmetic Piece on ANY Ped (`CPed*`)

Works on local player, remote MP peds, spawned peds, and NPCs without risking the async ped-despawn crash inside `StreamAndEquipItem`:

1. **Resolve ped gender bit** from `CPed*`:
   - `model_info = *(u64*)(ped + 0x20)`
   - `gender_hash = *(u32*)(model_info + 0x264)`
   - `gender = (gender_hash != 0 && gender_hash != 0xF6A70676) ? 1u : 0u`
2. **Build 12-byte MetaPed asset key** (`key[16]`, 16-byte aligned):
   - Call `metaped_build_var12_item(key, item_hash, gender, pack)` (`pack = 0` resolves the item's default pack `0x44E21C90`).
   - Validate `*(u32*)(key) == item_hash` (if zeroed, the item has no variant for that gender).
   - Set `key[10] = 0x0F` (request every LOD, matching the game's `StreamAndEquipItem`).
   - Key layout: `bytes[0..4] = item_hash`, `bytes[4..8] = pack_hash`, `byte[8] = (gender << 4) | type` (`type = 1` for item, `4` for look), `byte[9] |= 0x04`, `byte[10] = lod_mask (0x0F)`, `byte[11] = 0xFF`.
3. **Stream & poll residency (fire-and-forget, zero dangling ped refs):**
   - Check `metaped_is_asset_resident(key) -> u8`.
   - If not resident, call `metaped_request_asset(out_key16, key, 0, aligned_pos4, &empty_delegate0, &empty_delegate1)` where `aligned_pos4` is a 16-byte aligned `float[4]` (read with `vmovaps`) and each `Delegate` is a zeroed 32-byte `{ ctx, invoke, copy, destroy }`.
   - Verify `memcmp(out_key16, key, 12) == 0` (otherwise the game rejected the request). Poll residency across ticks.
4. **Equip once resident:**
   - **Engine path (preferred for AmericasM headless/remote peds):** Call `metaped_direct_equip_item(ped, key, /*mode=*/1, /*stamp=*/0, &empty_delegate0, &empty_delegate1) -> u8`.
   - **Script-native path:** Invoke native `0x33E80177B03DA5B6(PedRef, key_lo_u64, key_hi_u32, TRUE) -> BOOL`.

### 2.2 Equipping a Model's Built-In Whole Look (`looks.cpp` pipeline)

1. Call `model_info_from_hash(model_key_u64, &model_index_out, /*skipCheck=*/1) -> model_record*`.
2. Read `filed_hash = *(u32*)(model_record + 0x21C)` (`0` means no built-in looks).
3. Enumerate look `index = 0..N` via `metaped_default_look(key16, model_index, index)`: stops when `key_id == 0` or `key_pack != filed_hash`.
4. Stream `key16` via `metaped_request_asset` and poll `metaped_is_asset_resident(key16)`.
5. Fetch outfit record: `rec = metaped_outfit_record(key16)`, read `stamp = *(u64*)(rec + 0x3D8)`.
6. Apply whole look: `metaped_direct_equip_item(ped, key16, /*mode=*/2, stamp, &empty_delegate0, &empty_delegate1) -> u8` (retry if `0` while equip queue is busy).

### 2.3 Inspecting Worn Components, Removing Items & Clearing Categories

- **Inspect `CMetaPed` component list:**
  - `ecs_handle = *(u32*)(ped + 0x9C)`
  - `meta = ped_comp_variation_get(ecs_handle)`
  - `count = *(u32*)(meta + 0x160)` (guard `count <= 512`)
  - For `i in 0..count`:
    - `block = *(u64*)(meta + 0x168 + (i / 3) * 8)`
    - `entry = block + (i % 3) * 0x28`
    - `def = *(u64*)(entry + 0x00)` → `item_hash = *(u32*)(def + 0x50)`, `category_hash = *(u32*)(def + 0x54)`
    - `rec = *(u64*)(entry + 0x08)` → holds the piece's 12-byte key (scan `0..0x20` step 4 for `u32 == item_hash && byte[11] == 0xFF`).
- **Remove a single item by hash:**
  - **Engine:** `metaped_remove_item(ecs_handle, item_hash, /*hideProxy=*/0)`
  - **Script native:** `0xD91AA37E72B91618(PedRef, item_hash)`
- **Clear / remove a list of categories:**
  - **Engine:** `metaped_remove_categories(ped, &Slice{ categories_ptr, count, 0 }, /*removedOut=*/nullptr, /*flags=*/0x1D)`
  - **CRITICAL BODY-LAYER GUARD:** Never remove base skin/body categories (`basetops = 0x34596CE1`, `basebottoms = 0x4E347DC1`, `bodyuppers = 0x3817131D`, `bodylowers = 0x44925BFD`, `fullbody = 0xAC82AD6B`, `heads = 0x378AD10C`, `eyes = 0xEA24B45E`, `teeth = 0x96EDAE5C`, `skintone = 0x2B7F9BC8`). Only remove covering clothes if the ped has both `basetops`+`basebottoms` or `bodyuppers`+`bodylowers`; otherwise only strip accessories.

### 2.4 Story-Character Look Inventory Rebuild Pipeline (Optional)

For persistent story characters whose worn flags live in the inventory tree (`root` → character `0x4F31C2D3` → wardrobe `0x350BCC77` in slot `0x3DABBFA7`; natives: `GET_INVENTORY_ID = 0x5C09919CEC2DCB5D`, `GUID_FROM_ITEM = 0xE7A37576779202C1`, `GET_ITEM = 0x3B546F7668FF1710`, `GET_CHILD = 0xD4C7C4BB3265B7A0`, `EQUIP = 0x7AD89F2F8CBCEE1D`):
1. Compute `pedHandle` from `ped_pool` (`idx = ((ped - base) / elem_size) & 0x1FFFF`, `handle = (flags[idx] & 0xFFFE0000) | idx`).
2. `look_inv_new(&inv_out, &created_out, /*type=*/2)` → `look_inv_attach(ped, inv)` → `look_inv_fill(inv, ped, ref_pair_or_null, 0, 0, 0)` → `look_inv_build_async(inv, 1, &onBuilt, &onFailed)` using `look_inv_on_built` (`BuiltCtx` 20 bytes) and `look_inv_on_failed`.

### 2.5 Body-Shape, Face-Morph & Skin-Tone Pipeline

1. **Body-Shape Parameter Store (36 body fat/muscle/proportion sliders):**
   - `ecs = *(u32*)(ped + 0x9C)` → `ent = body_entity_from_ecs_id(ecs)`
   - Read byte indices `t3 = *g_body_comp_type3`, `t1 = *g_body_comp_type1`, `t2 = *g_body_comp_type2`.
   - Component lookup helper `comp(obj, ty)`: scan `k in 0..6` at `s = *(u8*)(obj + 0x18 + ty * 6 + k)`; first `s != 0x1E` returns `*(u64*)(obj + 0xA0 + s * 8)`.
   - Chain: `x = comp(ent, t3)` → `obj = *(u64*)(x + 8)` → `a = comp(obj, t1)` → `c = *(u64*)(a + 0x18)` → `idx = *(u8*)(c + 0xC0 + t2)` (`!= 0xFF`) → `store = *(u64*)(c + 0x10 + idx * 8)`.
   - Enumerate DOFs: `list = *(u64*)(store + 0x20)` (12-byte entries `{ u32 id, u32 type, u16 _, u16 slot }`), `count = *(u32*)(store + 0x50)`, `values = *(u64*)(store + 0x68)`. Body controls have `type == 0x2DEEFADD`.
   - Write slider: `body_set_control_param(store, control_id, float_value)` (safe range `[-0.5, 1.5]`).
   - Key control IDs (`{more, less}`): `chest_fat` (`0xFBC18785`/`0x47164EB7`), `chest_muscle` (`0xF8CA1901`), `belly_fat` (`0xEFC858C0`/`0x74A5940E`), `belly_muscle` (`0x860A629A`), `hip_fat` (`0x0978BF99`/`0x596B89F1`), `hip_width` (`0x6C83D62B`), `butt_size` (`0x5A502AE2`), `thigh_fat` (`0x525A6395`/`0x7636CA63`), `thigh_muscle` (`0x9E37DC2E`), `shoulder_muscle` (`0xAB82DA7B`), `biceps` (`0xC0FD5915`), `back_muscle` (`0x083E8443`).
2. **Body Scale (Height/Size):**
   - Write `size - 1.0f` (e.g., `0.0f` for 1.0x) into spare matrix `w` slots `+0x1C` and `+0x2C` of `ped + 0x40`, plus companion matrices `*(ped + 0x28) + 0x160`, `*(ped + 0x28) + 0x1E0`, and `*(ped + 0x38) + 0x50` (re-applied per frame).
3. **Face-Morph (30 Head/Jaw/Chin/Cheek/Eye/Ear/Neck Bones):**
   - Post-pose hook on `skel_pose_from_anim_frame` (first 19 bytes are register pushes + `sub rsp, 0x128`, clean trampoline).
   - Resolve bone indices via `skel_get_bone_index(skel_data, bone_hash)` (e.g., `bm_head`, `fb_jaw`, `bm_chin`, `bm_l_cheek`/`bm_r_cheek`, `fb_l_eyeball`/`fb_r_eyeball`, `earrig_l_canal`/`earrig_r_canal`, `bm_throat2`).
   - Steer offsets using `skel_get_bone_world_pos` and `skel_get_bone_world_rot`, then rebuild object-space transforms with `skel_update_object_matrices(skel)`.
   - Expression float alternative: `ped_meta_set_anim_expr_float` (already in `americasm-signatures.toml`).
4. **Skin Tone & Cosmetics:**
   - `skintone` (`joaat("skintone") = 0x2B7F9BC8`) is a MetaPed body-person category (`kBody`) owned by the base ped model.
   - Makeup (`makeuplipstick = 0x9F7CE58F`, `makeupeyeshadow = 0x8CBFFD53`, `makeupeyeliner = 0x424F80A0`), eyebrows (`brows = 0x7C50AD43`), brow/hair colors (`browscolor = 0xBC5D1108`, `haircolor = 0x83BC550A`), nails, tattoos, piercings, and grills are standard equippable MetaPed catalog items applied through the Section 2.1 pipeline.

---

### 2.6 PE-Verified Unique AOB Signatures (`game_scarlett_master.exe` — 29/29 1/1, Zero Hardcoded RVAs)

#### Already Present in `K:\AmericasM-v3\americasm-signatures.toml` (Reuse Directly — 4/4 Verified 1/1)

| Existing Signature Name | Role in MetaPed / Wardrobe Pipeline |
| :--- | :--- |
| `model_info_from_hash` | `CBaseModelInfo* ModelInfo(u64 modelKey, u32* modelIdxOut, u8 skipCheck)` |
| `ped_pool` | Global `CPed` pool pointer (for computing ped pool handle) |
| `ped_comp_variation_get` | `CMetaPed* GetMetaPed(u32 ecsHandle)` |
| `metaped_build_var12_item` | `u8* BuildItemKey(u8 key[12], u32 itemHash, u32 gender, u32 pack)` |

*(Also already present: `ped_meta_set_anim_expr_float` for animation expression floats.)*

#### New Signatures — Ready to Append to `americasm-signatures.toml` (25/25 PE-Verified 1/1 Unique)

```toml
# ---------------------------------------------------------------------------
# MetaPed Wardrobe Equip/Remove/Clear, Looks & Body-Shape/Face-Morph (25/25 PE-verified 1/1)
# ---------------------------------------------------------------------------

[[signatures]]
name = "resolve_ped_from_ref"
pattern = "56 48 83 EC 20 E8 ?? ?? ?? ?? 48 85 C0 74 1E 48 89 C6 48 8B 00 BA 59 16 82 94 48 89 F1 FF 50 08 84 C0 74 09"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_remove_categories"
pattern = "41 56 56 57 55 53 48 83 EC 30 48 85 C9 74 48 83 7A 08 00 48 89 D7 74 3F 8B A9 9C 00 00 00 44 89 CB 4C 89 C6"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_remove_item"
pattern = "56 57 55 53 48 83 EC 28 44 89 C3 89 D6 89 CD E8 ?? ?? ?? ?? 48 85 C0 74 23 89 E9 48 89 C7 E8 ?? ?? ?? ?? 44"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_is_asset_resident"
pattern = "56 57 48 83 EC 28 48 89 CE 48 8D 7C 24 20 48 89 F9 48 89 F2 E8 ?? ?? ?? ?? 8A 56 0A 48 89 F9 E8 ?? ?? ?? ??"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_request_asset"
pattern = "56 57 48 83 EC 78 4C 89 C8 4C 8B 8C 24 B8 00 00 00 48 89 CF 48 8B 8C 24 B0 00 00 00 48 89 D6 48 8D 54 24 50"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_direct_equip_item"
pattern = "56 57 53 48 81 EC 90 00 00 00 48 8B B4 24 D8 00 00 00 48 8B 84 24 D0 00 00 00 4C 8D 54 24 70 4C 8D 5C 24 50"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_stream_and_equip_item"
pattern = "41 57 41 56 56 57 55 53 48 81 EC 58 01 00 00 48 8B 41 20 48 89 CF 4C 89 CE 44 89 C3 89 D5 44 8B B0 64 02 00 00"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_outfit_record"
pattern = "56 57 53 48 83 EC 30 48 8D 74 24 28 48 89 CA 48 89 F1 E8 ?? ?? ?? ?? 8B 3E 85 FF 0F 84 D4 00 00 00 48 8D 0D"
resolve = "direct"
offset = 0

[[signatures]]
name = "metaped_default_look"
pattern = "56 57 55 53 48 83 EC 28 48 89 CE C7 41 08 00 00 03 FF 48 C7 01 00 00 00 00 C6 41 08 04 89 D1 44 89 C3 89 D5"
resolve = "direct"
offset = 0

[[signatures]]
name = "look_inv_new"
pattern = "56 57 53 48 83 EC 20 48 89 CE 48 8D 0D ?? ?? ?? ?? 44 89 C3 48 89 D7 E8 ?? ?? ?? ?? C6 07 00 83 3D ?? ?? ?? ??"
resolve = "direct"
offset = 0

[[signatures]]
name = "look_inv_attach"
pattern = "41 B0 02 E9 ?? ?? ?? ?? CC CC CC CC CC CC CC CC 56 48 83 EC 20 89 CE 48 8D 0D ?? ?? ?? ?? E8 ?? ?? ?? ?? 89 F1 E8 ?? ?? ?? ?? 48 85 C0 74 07 89"
resolve = "direct"
offset = 0

[[signatures]]
name = "look_inv_fill"
pattern = "55 41 57 41 56 41 55 41 54 56 57 53 48 81 EC A8 00 00 00 48 8D AC 24 80 00 00 00 41 89 CC 4C 89 4D A0 66 41"
resolve = "direct"
offset = 0

[[signatures]]
name = "look_inv_build_async"
pattern = "41 56 56 57 53 48 81 EC 98 00 00 00 89 CE 48 8D 0D ?? ?? ?? ?? 4D 89 CE 4C 89 C7 89 D3 E8 ?? ?? ?? ?? 89 F1"
resolve = "direct"
offset = 0

[[signatures]]
name = "look_inv_on_built"
pattern = "56 57 48 83 EC 78 44 8B 01 49 81 F8 FF FF 01 00 0F 84 DA 00 00 00 48 8B 15 ?? ?? ?? ?? 44 89 C0 25 FF FF 01"
resolve = "direct"
offset = 0

[[signatures]]
name = "look_inv_on_failed"
pattern = "8B 09 E9 ?? ?? ?? ?? CC CC CC CC CC CC CC CC CC 56 48 83 EC 60 8B 01 48 3D FF FF 01 00 74 6C 4C 8B 05 ?? ?? ?? ?? 89 C2 81 E2 FF FF 01 00 4D 8B"
resolve = "direct"
offset = 0

[[signatures]]
name = "body_entity_from_ecs_id"
pattern = "48 83 EC 28 E8 17 00 00 00 48 85 C0 74 09 48 8B 40 30 48 83 C4 28 C3 31 C0 EB F7 CC CC CC CC CC B8 11 05 00"
resolve = "direct"
offset = 0

[[signatures]]
name = "body_set_control_param"
pattern = "41 57 41 56 41 55 41 54 56 57 55 53 48 83 EC 58 C5 F8 29 7C 24 40 C5 F8 29 74 24 30 80 B9 E8 00 00 00 01 75"
resolve = "direct"
offset = 0

[[signatures]]
name = "g_body_comp_type1"
pattern = "0F B6 05 ?? ?? ?? ?? B9 00 00 00 FF 01 C0 48 8D 44 40 01 41 89 C8 81 C1 00 00 00 01 41 C1 F8 18"
resolve = "rip_rel32"
disp_offset = 3
instr_end_offset = 7

[[signatures]]
name = "g_body_comp_type2"
pattern = "0F B6 0D ?? ?? ?? ?? 48 8B 87 98 00 00 00 0F B6 8C 08 C0 00 00 00 48 81 F9 FF 00 00 00 74 07 48"
resolve = "rip_rel32"
disp_offset = 3
instr_end_offset = 7

[[signatures]]
name = "g_body_comp_type3"
pattern = "0F B6 0D ?? ?? ?? ?? 48 89 FA 01 C9 48 8D 0C 49 44 8A 44 08 18 41 80 F8 1E 75 3E 41 89 C8 46 8A"
resolve = "rip_rel32"
disp_offset = 3
instr_end_offset = 7

[[signatures]]
name = "skel_get_bone_index"
pattern = "41 57 41 56 41 55 41 54 56 57 55 53 48 83 EC 38 4C 63 69 14 45 31 E4 4D 85 ED 7E 6F 4C 8B 71 18 4C 89 C6 48"
resolve = "direct"
offset = 0

[[signatures]]
name = "skel_update_object_matrices"
pattern = "56 57 48 83 EC 28 8B 81 D4 01 00 00 85 C0 7E 4A 48 89 CE 48 8B 09 31 FF EB 11 66 0F 1F 44 00 00 48 FF C7 48"
resolve = "direct"
offset = 0

[[signatures]]
name = "skel_pose_from_anim_frame"
pattern = "41 57 41 56 41 55 41 54 56 57 55 53 48 81 EC 28 01 00 00 C5 78 29 9C 24 10 01 00 00 C5 78 29 94 24 00 01 00 00 C5 78 29 8C 24 F0 00 00 00 C5 78 29 84 24 E0 00 00 00 C5 F8 29 BC 24 D0 00 00 00 C5 F8 29 B4 24 C0 00 00 00 8B 41 14 4C 89 44 24"
resolve = "direct"
offset = 0

[[signatures]]
name = "skel_get_bone_world_pos"
pattern = "56 57 48 83 EC 68 C5 F8 29 74 24 50 41 83 F8 FF 0F 84 4D 01 00 00 4C 63 89 D8 01 00 00 48 8B 01 4D 63 D8 4F"
resolve = "direct"
offset = 0

[[signatures]]
name = "skel_get_bone_world_rot"
pattern = "56 57 48 81 EC 98 00 00 00 C5 78 29 8C 24 80 00 00 00 C5 78 29 44 24 70 C5 F8 29 7C 24 60 C5 F8 29 74 24 50 48 89 D6 48 89 CF 41 83 F8 FF 0F 84 27 02 00 00 48 63 8F D8 01 00 00"
resolve = "direct"
offset = 0
```

---

## 3. Curated Clean-Room MetaPed & Wardrobe Data Tables

### 3.1 Working Customizable Male & Female Base MetaPed Models

All models below support full MetaPed component attachment (`basetops` / `basebottoms`) and are verified in Kerosene's catalog:

| Model Name | Gender | Role / Notes | 64-Bit Model Key (`MurmurHash3_x64_128` lo) |
| :--- | :--- | :--- | :--- |
| `player_story000_00` | Male / Story | Primary protagonist base (Jason perschar `0x072B3FF4`, body item `0x28B9713F`; Lucia perschar `0xD058819F`, body item `0xF31883A7`) | `0x6B13B6B43F959856` |
| `ag_beu_player01_m_00` | Male | Customizable MP/player base (Male 01) | `0x682F75490EDA43FB` |
| `ag_beu_player03_m_00` | Male | Customizable MP/player base (Male 03) | `0x04394769D3930D70` |
| `ag_tss_player01_m_00` | Male | Customizable MP/player base (TSS Male 01) | `0x16B317AFC9C8EF3E` |
| `ag_beu_player02_f_00` | Female | Customizable MP/player base (Female 02) | `0xFAAFCB17DB4446FE` |
| `ag_tss_player02_f_00` | Female | Customizable MP/player base (TSS Female 02) | `0x7993ED5CA8978529` |
| `a_m_m_aa_corporate_formal_mixed_high_00` | Male | Ambient MetaPed Male (has `basetops`/`basebottoms`) | `0x37E46824DE0001A9` |
| `a_m_m_aa_bigshot_beachpop_mixed_high_00` | Male | Ambient MetaPed Male (beach/casual base) | `0x32EDCFD0174003E8` |
| `a_f_m_aa_corporate_formal_mixed_high_00` | Female | Ambient MetaPed Female (has `basetops`/`basebottoms`) | `0x05FE32FB3876D61D` |
| `a_f_m_aa_touristhigh_mixed_mixed_high_00` | Female | Ambient MetaPed Female (casual base) | `0x7CA631FEDD1F9B70` |

### 3.2 Curated Verified Wardrobe Item Hashes per Slot

All 32-bit item hashes below are drawn directly from `wardrobe_catalog.inc` (6,311 items total across 43 categories) and equip cleanly via `metaped_build_var12_item` (`pack = 0`) + `metaped_request_asset` + `metaped_direct_equip_item`.

#### Hair (`Hairstyles` — 16 items)

| Item Hash | Gender | Display Name |
| :--- | :--- | :--- |
| `0xFBBF3287` | Any | Angular Lines Buzz Cut |
| `0x0AD3D798` | Any | Aqua Blue Twinkle Buzz Cut |
| `0x8EFB448A` | Any | Backswept Mullet |
| `0x3CF07332` | Any | Backswept Spiky |
| `0x935C3E48` | Any | Beachy Waves |
| `0x1037C777` | Any | Beaded Cornrows Fade |
| `0x69D7CBBD` | Any | Black Ear Web Buzz Cut |
| `0x9A1FF76A` | Any | Black Parallel Bars Faux Hawk |
| `0xE6A55669` | Any | Black Web Fade & Mohawk |
| `0xAB8F7BDD` | Any | Black Web Faux Hawk |
| `0x29C6BDA7` | Any | Black-Blonde Ombré Web Skullet |
| `0x3F0A22D4` | Any | Bleached Cobra Faux Hawk |
| `0x7C47AE26` | Any | Bleached Flames Buzz Cut |
| `0x685F13E9` | Any | Bleached Geo Diamond Faux Hawk |
| `0xFBE074E4` | Any | 90s Beachy Waves |
| `0xB54C9127` | Any | 90s Preppy |

#### Facial Hair / Beard (`Facial Hair` — 16 items)

| Item Hash | Gender | Display Name |
| :--- | :--- | :--- |
| `0x8806044F` | Male | 5 O'Clock Shadow |
| `0x24CDC4D4` | Male | Boxed Beard |
| `0x52459A07` | Male | Chevron Beardstache |
| `0x673142A6` | Male | Chevron Mustache |
| `0x11399DAC` | Male | Chevron Woodsprite |
| `0x04BCFEF3` | Male | Circle Beard & Goatee |
| `0xE219B9AD` | Male | Circle Beard & Growth |
| `0xB0AF6339` | Male | Designer Stubble |
| `0xBA1E795F` | Male | Door Knocker |
| `0x8C5B9DDA` | Male | Friendly Mutton Chops |
| `0x0CB68EE6` | Male | Full Beard & Chin Puff |
| `0x6F655A02` | Male | Garibaldi |
| `0x96CA28CB` | Male | Half Horseshoe & Chin Patch |
| `0x078C943A` | Male | Half Horseshoe Mustache |
| `0x195A26F5` | Male | Heavy Growth |
| `0x43987B75` | Male | Heavy Stubble |

#### Eyebrows & Brow/Facial Hair Color (`Eyebrows` + `Facial Hair & Brow Color` — 15 items)

| Item Hash | Gender | Sub-Category | Display Name |
| :--- | :--- | :--- | :--- |
| `0x87DC3486` | Any | Eyebrows | Black Gel |
| `0xC5853363` | Any | Eyebrows | Clear Glossy Soap |
| `0x3FB391E1` | Any | Eyebrows | Pale Brown Gel |
| `0xFE41A91E` | Any | Eyebrows | Ruby Red Gel |
| `0x299E5342` | Any | Eyebrows | White Gel |
| `0x37C7EC24` | Any | Facial Hair & Brow Color | Balayage Blonde |
| `0x60F85E8E` | Any | Facial Hair & Brow Color | Blonde Ash |
| `0xCEA0725E` | Any | Facial Hair & Brow Color | Blonde Balayage |
| `0xA1A05CA2` | Any | Facial Hair & Brow Color | Brown with Blonde Highlights |
| `0x2B7910FF` | Any | Facial Hair & Brow Color | Copper Brown |
| `0xFE4C15FC` | Any | Facial Hair & Brow Color | Dark Blonde Ombré |
| `0x76A70332` | Any | Facial Hair & Brow Color | Dark Brown |
| `0x3C481C27` | Any | Facial Hair & Brow Color | Dark Brown Variegated |
| `0x0F893530` | Any | Facial Hair & Brow Color | Dark Chestnut Brown |
| `0xE9320A85` | Any | Facial Hair & Brow Color | Extra Light Blonde |

#### Tops & Jackets (`T-Shirts & Tops`, `Hoodies`, `Jackets & Coats` — 16 items)

| Item Hash | Gender | Sub-Category | Display Name |
| :--- | :--- | :--- | :--- |
| `0xC04C0DEC` | Male | T-Shirts & Tops | 247 Big Chug T-Shirt (Light Pink) |
| `0xCF26ABA1` | Male | T-Shirts & Tops | 247 Chuggernaut T-Shirt (White) |
| `0x2468B0C7` | Male | Hoodies | 777 Hoodie (Black) |
| `0xA81036B8` | Male | Hoodies | Abuse Hoodie (Off-White) |
| `0xD1D1E5C2` | Male | Hoodies | Basic Zipped Hoodie (Dark Blue) |
| `0x0C6BC76F` | Male | Jackets & Coats | Adorn Bomber Jacket (Black, Beige & Red) |
| `0xCC330494` | Male | Jackets & Coats | AES Bomber Jacket (Black) |
| `0x0A9EB194` | Male | Jackets & Coats | Benefactor Denim Jacket (Dark Faded Indigo) |
| `0xC2896A70` | Female | T-Shirts & Tops | 247 Big Chug T-Shirt (Light Pink) |
| `0x7B585C0F` | Female | T-Shirts & Tops | 247 Chuggernaut T-Shirt (White) |
| `0x7ED8F429` | Female | Hoodies | Baddie Cropped Hoodie (Light Gray Heather Melange) |
| `0xF183CFBF` | Female | Hoodies | Baddie Zipped Hoodie (Cornflower Blue) |
| `0x1BE2FD88` | Female | Hoodies | Basic Zipped Hoodie (Gray Heather Melange) |
| `0x315C9C28` | Female | Jackets & Coats | Andy's Biker Jacket (Black Distressed Leather) |
| `0xBD120A32` | Female | Jackets & Coats | Anna Rex Frayed Jacket (Medium Faded Indigo) |
| `0x397A0304` | Female | Jackets & Coats | Baddie Cropped Denim Jacket (Light Faded Black) |

#### Pants (`Pants` — 16 items)

| Item Hash | Gender | Display Name |
| :--- | :--- | :--- |
| `0x9D58B3A0` | Male | AAA Track Pants (Black) |
| `0x0A2F89BC` | Male | Bigness Popper Joggers (Dark Blue & Cinnamon) |
| `0x239BE3CC` | Male | Classic Joggers (Black) |
| `0x918988BB` | Male | Cuffed Joggers (Black) |
| `0x3177DB2B` | Male | Cuffed Sweatpants (Dark Blue) |
| `0x1B3B55D9` | Male | Distressed Leather Jeans (Black) |
| `0x6FA72E98` | Male | Distressed Regular Fit Jeans (Dark Sand Wash) |
| `0x22E2568E` | Male | Distressed Slim Fit Jeans (Raw Indigo) |
| `0x0161CA1E` | Female | Adorn Baggy Jeans (Light Gray Wash Paisley) |
| `0x97B29BB9` | Female | Baggy Cargo Jeans (Light Faded Indigo & Silver) |
| `0xE088AD64` | Female | Baggy Cargos (Black) |
| `0x0FB30FE7` | Female | Baggy Jeans (Black Leather) |
| `0xD4FE0A26` | Female | Bigness Popper Joggers (Dark Blue & Cinnamon) |
| `0xF1C856BD` | Female | Broker Joggers (Light Gray Heather Melange) |
| `0x0527B547` | Female | Cuffed Joggers (Black) |
| `0x99834301` | Female | Cuffed Sweatpants (Dark Gray Heather Melange) |

#### Shoes (`Shoes` — 16 items)

| Item Hash | Gender | Display Name |
| :--- | :--- | :--- |
| `0x32EDDEE1` | Male | Aged Eris Rook 1 High (Navy & White) |
| `0xB4C7E277` | Male | Ankle Cushion Logger Boots (Black) |
| `0xC736956B` | Male | Basic Cross Trainers (Beige & Red) |
| `0x7A64625A` | Male | Basic Slides (Black & White Checked) |
| `0x8CDE9F61` | Male | Basketball Low Tops (Black & White) |
| `0xAA78111C` | Male | Bocadillos Flip Flops (Yellow & Blue) |
| `0x3DBB2BBA` | Male | Canvas High Tops (Brown & Green Tiger Camo) |
| `0x3EC92954` | Male | Canvas Low Tops (Almond) |
| `0x402A97EB` | Female | Aged Eris Rook 1 High (Blue & White) |
| `0xAF3B792A` | Female | Ankle Cushion Logger Boots (Black Leather) |
| `0xABDDBA20` | Female | Ankle Strap Stilettos (Black Diamanté) |
| `0xD59D86AE` | Female | Ankle Work Boots (Black) |
| `0x67529CC3` | Female | Ballet Flats (Black Polyester Mesh) |
| `0xFCB82413` | Female | Basic Cross Trainers (Beige & Red) |
| `0xB3F26C1D` | Female | Basic Slides (Black & White Paisley) |
| `0x43ACF15D` | Female | Basketball Low Tops (Almond & White) |

#### Hats, Glasses & Accessories (`Hats & Caps`, `Glasses`, `Necklaces & Chains` — 16 items)

| Item Hash | Gender | Sub-Category | Display Name |
| :--- | :--- | :--- | :--- |
| `0xED843525` | Male | Hats & Caps | 'J' Baseball Cap (Vibrant Magenta) |
| `0x35D3D400` | Male | Hats & Caps | Adorn Tied Bandana (Black Paisley) |
| `0xA71F3E5D` | Male | Hats & Caps | Aimtru Boonie Hat (Black) |
| `0x6E2A9DB7` | Female | Hats & Caps | 'L' Baseball Cap (Light Teal) |
| `0x09E213DE` | Female | Hats & Caps | Aimtru Boonie Hat (Black) |
| `0x49E1B68A` | Female | Hats & Caps | Akedo Bucket Hat (Retro Pixelated) |
| `0x614A7A58` | Male | Glasses | Browline Shades (Black) |
| `0x063F058E` | Male | Glasses | Classic Aviators (Gold & Purple) |
| `0x4DE8A2C7` | Male | Glasses | Curved Wrap Shades (Black) |
| `0xAA4393DC` | Female | Glasses | Butterfly Shades (Black) |
| `0x25AC7B5A` | Female | Glasses | Cat Eye Shades (Black) |
| `0xE9B982D4` | Female | Glasses | Donnie's Aviators (Gold & Yellow) |
| `0x0EB4140C` | Male | Necklaces & Chains | Chunky Curb Chain (Platinum) |
| `0x7394658E` | Male | Necklaces & Chains | Classic Cuban Chain (Gold) |
| `0x2C072DCD` | Female | Necklaces & Chains | Bead Choker (Monochrome) |
| `0x44721EF4` | Female | Necklaces & Chains | Beaded Choker (Black & Teal) |
