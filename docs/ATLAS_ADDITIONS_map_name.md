# Atlas additions: own name on the pause map (2026-12-12, 1.2 thread)

For ENGINE_ATLAS.md §11 (UI / pause map) and the open item "map player label" [BASE].
Binary: game_scarlett_master.exe of 2026-11-23 (same RVAs as the atlas appendix).

| Name | Where | What | Status | Source |
|---|---|---|---|---|
| `map_mgr + 0x4BC` (u32) | `*(base + map_manager 0x74FC260)` | Handle (`CBlip + 0x140`) of the blip the pause map cursor ring rests on; `0` when the ring is on no blip. Read live: set to `0x1402` on the player arrow, `0` off it. | LIVE | MAPN |
| `map_mgr + 0x430` (f32 x, y) / `+0x438` | same | Map cursor world x/y (snaps to the hovered blip's position), then z. | LIVE | MAPN |
| blip slot from handle | `g_BlipPool` | slot index = `handle >> 8`, low byte = generation; check `CBlip + 0x140 == handle`. | LIVE | MAPN |
| `CBlip + 0xD0` (f32 x, y, z) | blip | World position. The player's arrow blip (name hash `0x3EA0A440`, display mask `+0xA9 = 0xFF`) follows the local ped, so its x/y equals the player's. Its `+0xB0` target did not match either local-ped test used by the story-blip sweep. | LIVE | MAPN |

Findings without a fix:
- The game shows no tooltip on the player's own arrow in MP (tooltip card `7EB7CC0E` stays hidden). The map scene holds a hidden mini card `DA331CF5` with a text node `20FF0BC7` whose default raw text is `Player` (probably the card for other players' blips). Writing its visible byte (`obj + 0x154`) directly does not show it: visibility must go through `fwui SetVisible`.
- The protagonist cards (`ADB72319` / `5E7F7788`, texts `JASON`, `LUCIA CAMINOS`, `JASON DUVAL`) are story UI and stay hidden.

Fix shipped (1.2): `pause_ui::map_hovers_own_arrow` reads the hovered handle, finds the blip and compares its x/y with the local player's (3 m). While true, the overlay draws the player's name in a small card beside the mouse cursor (`overlay_ui::render_map_self_label`). Live-verified: label on the arrow, gone off it.
