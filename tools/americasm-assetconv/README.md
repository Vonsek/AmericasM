# Offline resource inventory

Run from the workspace with a read-only source tree and a fresh output directory outside the tree and repository.

```text
cargo run --locked --release -p americasm-assetconv -- inventory INPUT OUTPUT [NAME_LIST ...]
cargo test --locked -p americasm-assetconv
```

The command walks nested folders. It never launches a game, downloads data or exports pixels. Use only locally authorized inputs. Keep reports and optional name lists private. The reader uses the raw DEFLATE and JOAAT routines from AmericasM V4.

* `files.tsv` counts all files and on-disk bytes by extension. Only the RSC7 formats below are decoded. Unsupported versions or invalid referenced structures in those formats fail the run with the input path.
* `textures.tsv` groups texture objects by source extension, dimensions, mip count and legacy format code. Includes YTD, YDR shader groups, YDD drawables, primary YFT drawables and YPT texture dictionaries. Repeated pointers within a file count once. Mip bytes sum encoded image blocks, excluding resource padding. These counts describe referenced dictionaries, without deduplication between files or measurement of runtime memory.
* `missing.tsv` lists YMAP references that cannot be matched to the expected local assets. YTYP definitions link to YDR, YFT or a member of a specific YDD. Interior instances count by their definition. Children of a local MLO definition (`mlo_child`) and of its entity sets (`mlo_entity_set`) count once per definition, not per placement. External stock assets are outside this check. Grass and named vehicle generators get separate rows. Zero vehicle IDs are skipped.
* `interiors.tsv` has one row per MLO archetype, defined locally or placed by a YMAP. Local definitions report rooms, portals, entity sets, children and a local radius: the largest distance of a room corner (room 0, the limbo room, is left out when others exist) or child origin from the interior origin. The world bounds are each placement origin plus or minus that radius times the largest placement scale, so they hold for any rotation. Portals that name a room outside the table or do not have four corners are listed as issues. A room, portal or entity set table that cannot be read is reported as `unparsed` on that row, and the run continues. Placements without a local definition are `absent`; they may be stock interiors.
* `collisions.tsv` reads the header of every `.ybn` (RSC7 v43) root bound and of the bound a `.ydr` carries at `+0xC8`: shape type and AABB, with `ok`, `inverted`, `non_finite` or `unknown_type`. It lists each `physicsDictionaries` name from YMAPs with or without a local `.ybn`. Each local drawable or fragment archetype gets one status: `ydr_embedded_bound`, `ybn_name_match` (archetype, asset or physics dictionary name equals a `.ybn` stem), `fragment_not_inspected`, `physics_dictionary_not_local` or `no_collision_found`. Matches are by name. The shapes themselves are never decoded or converted.
* `vehicles.tsv` reads XML `.meta` files by root element, never by file name: `CVehicleModelInfo__InitDataList`, `CHandlingDataMgr`, `CVehicleModelInfoVariation` and `ShopPedApparel`. Each vehicle row reports its `.yft`, `_hi.yft`, embedded `.yft` texture count, `txdName` dictionary, local handling and variation entries. `missing_yft` means no local model; `missing_txd` means neither the named `.ytd` nor embedded textures exist locally. Extra rows list `.yft` files no vehicle or map archetype names, and handling or variation entries without a vehicle. A handling ID that is not local may be a stock handling entry.
* `clothing.tsv` pairs clothing drawables and diffuse textures by name: `<ped>_<dlc>^jbib_000_u.ydd` with `<ped>_<dlc>^jbib_diff_000_a_uni.ytd`, and props `<ped>_p_<dlc>^p_head_000.ydd` with `p_head_diff_000_a.ytd`. Files without `^` use their folder as the prefix. Rows flag drawables without a texture, a missing previous index and textures without a drawable. Each `ShopPedApparel` file checks for `<ped>_<dlc>.ymt` and matching drawables. The `.ymt` is not decoded.
* `summary.txt` is written last. Entity bounds use world-space placement origins, including MLO instances. The second envelope includes grass batch bounds and generator origins. Neither measures mesh extents or the target world's bounds. Later lines count missing rows by reason and the problems in each table, then list any notes about optional tables that could not be read.

A missing local match may be a stock reference. Distinguish an absent asset or absent match from an existing file without an archetype, an empty asset name or a conflicting asset type. Names are candidates only. The binary references use 32-bit hashes and collisions are possible. Optional UTF-8 lists accept one candidate per line or `name=value`. Only the name is used. Blank candidates preserve an unresolved hash and its placement count.

The tool refuses to replace existing report files. Use a new output directory for each run. A failed write may leave partial tables, so check the exit code before reading results.

## Offline static building experiment

Use a fresh destination under private scratch storage outside the checkout.

```text
cargo run --locked --release -p americasm-assetconv -- building test_prop INPUT.ydr INPUT.ytd NEW_DIRECTORY
```

Reads a PC RSC7 v165 high-detail drawable with 36 or 52 byte vertices, its embedded images and a v13 dictionary. Accepts BC1, BC3, BC4 and BC5. The single-building limits are 128 MiB of linear image blocks, 4096 geometries and one million vertices and triangles each. Writes a standalone ZDR, synthetic ZTYP and raw-chunk TTPF. Before writing, the converter reads all three back to check geometry, material indices, diffuse keys, archetype identity, bounds and bounding sphere, and every mip. After writing it reads the files from disk, requires identical bytes and repeats every check. A failed write or readback removes the new directory.

Only diffuse keys are bound to the target prop shader. The auxiliary count reports unbound normal and specular references. `source_collision` reports the header of a bound embedded in the source drawable. Lower detail models, collision, runtime registration, rendering and lighting are outside this offline command. Keep inputs and outputs local.

## Offline static prop resource

```text
cargo run --locked --release -p americasm-assetconv -- bundle test_prop INPUT.ydr INPUT.ytd NEW_RESOURCE_DIRECTORY [COLLISION.ybn]
```

Runs the building conversion, then writes a resource folder: `resource.toml` (`api_version = 2`, the `stream` capability and the three files under `[stream].assets`) and `stream/test_prop.{zdr,ztyp,ttpf}`. The name must also be a valid resource name, so Windows device names such as `con` are refused. Collision is checked, never converted, because no RAGE9 static bounds writer has been verified. A bound embedded in the drawable and an optional `.ybn` must have a known shape type, finite and ordered bounds, and overlap the drawable bounds. After writing, the command reads back the manifest, requires exactly those four entries and verifies the three binaries again. Any failure removes the new folder.

The client registrar on `4657e957` skips `.ttpf`, so the textures are delivered but not registered until the client accepts that extension. Without collision the prop has no physics in the game. Test the resource in a game session before publishing it.
