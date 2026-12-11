# Third-Party Notices

This project incorporates specifications, research notes, and catalog data derived from the following MIT-licensed third-party open-source software.

---

## ACDevkit/Kerosene

- **Repository:** https://github.com/ACDevkit/Kerosene (https://kerosene.gg)
- **License:** MIT License
- **Used for:** RAGE9 64-bit `MurmurHash3_x64_128` model key formula, vehicle/ped model catalog, MetaPed wardrobe item catalog and equip/remove/clear pipeline documentation, character looks pipeline, and body-shape/face-morph research notes (`docs/kerosene_rage9_spec.md`). The game-character list (`crates/americasm-proto/src/ped_catalog/table.rs`: model names and their groups) and the MetaPed clothing category names used to take a game character's own pieces off come from Kerosene's model list and category table; every listed model was then loaded as the player in game by AmericasM's own sweep.
- **Upstream Research Attribution (as noted in Kerosene's MIT-licensed source comments):** Kerosene's `bodyshape.cpp` notes that the underlying body-control store chain, setter, and bone lookup research originated with KLVS and Z-ROX, with Kerosene's implementation written independently under the MIT License with permission.

```text
MIT License

Copyright (c) 2026 ACDevkit and the Kerosene contributors (https://github.com/ACDevkit/Kerosene, https://kerosene.gg)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## Geckomacabre/vimp and ReVIved-MP (research reference only)

- **Repositories:** https://github.com/Geckomacabre/vimp (commit `c4a47fe`, GPL-3.0), which credits ReVIved-MP (DerpyLeader) for several findings.
- **Used for:** published engine facts for the same game build (function addresses and their first bytes, component lookup slots, the 100-entry new-vehicle table) and multiplayer behaviour ideas: removing cars that block a remote car's spawn, waiting while the game's new-vehicle table fills, height rules for remote players (jumps, roofs), and component checks before calls on far peds.
- **No source code from either project is included.** Every address was checked against our own copy of the game before use, and all code here was written independently.
