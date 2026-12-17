# Appearance API and clothing shops

Two resources change how players look after the Character Creator:

- `americasm-appearance`: the script API, the shop browser (try pieces on, pay for what you keep)
  and the `illenium-appearance` / `fivem-appearance` exports.
- `americasm-clothing`: clothing stores, barbers and cosmetic surgeons with map blips and walk-in
  prompts, using the browser above with prices from its `shared/config.lua`.

Turn them on in `server.cfg`:

```
ensure americasm-appearance
ensure americasm-clothing
```

When `americasm-clothing` runs, `americasm-shops` leaves the clothing and barber zones to it.

## What a look is

`GetPlayerAppearance(playerId)` (a native on both sides) returns the saved look, or nil before
the player has a character:

| Field | Meaning |
| --- | --- |
| `model` | Model key, `"0x"` + 16 hex digits |
| `top`, `undershirt`, `pants`, `shoes`, `hat`, `glasses`, `accessories` | Clothing |
| `hair`, `hairColor`, `beard`, `eyebrows` | Barber |
| `outfit` | Outfit hash of a game character model (0 = its default) |
| `settings` | Creator settings by key: 0-255 body controls in thousandths (-500 to 1500), 256-511 picks |
| `firstName`, `lastName` | Character name |

A slot value `n` is the n-th piece of that slot for the body (male or female), `0` is none (or
the body's default for top, pants, shoes and hair). The lists, with names, are in
`americasm-appearance/ui/catalog.js`; counts per body are in `shared/catalog_data.lua`. Both are
generated from the client's wardrobe tables, so they always match what players see.

`SetPlayerAppearance(playerId, patch)` (server) changes any of these fields and saves them; other
players see the change. `settings = { [5] = 800, [6] = false }` sets body control 5 and removes 6.
A patch with a setting out of range is refused as a whole.

The Creator's body controls, keys 0 to 9: chest muscle, core, biceps, back, shoulders, hip size,
hip width, seat, thigh size, thigh muscle.

## Opening the shop browser from a script

```lua
exports['americasm-appearance']:OpenCreator(source, {
    mode = 'clothing',            -- 'clothing', 'barber', 'surgeon' or 'full'
    categories = { 'top', 'pants', 'hat' }, -- leave out for every slot of the mode; 'body' for sliders
    prices = { top = 150, default = 60 }, -- or one number per change; 'body' is charged once
    allowed = { hat = { min = 0, max = 40 } }, -- per slot: list of values or a range
    free = false,                 -- true: nothing is charged
    title = 'Police locker',
    zone = { x = 0.0, y = 0.0, z = 0.0, radius = 10.0 }, -- closes (and undoes) when they walk out
}, function(result)
    -- result.ok, result.price, result.changed (slot keys), result.reason, result.appearance
end)
```

While the browser is open the player tries pieces on and everyone sees them. **Buy** charges cash
(then bank) for the pieces that changed; if the money is not there, the old look comes back.
**Cancel**, walking out of the zone, ten minutes without buying, or quitting the game also bring
the old look back (a player who quits gets it back on their next join).

Other exports: `GetPlayerAppearance`, `SetPlayerAppearance` (also takes an illenium appearance),
`CloseCreator`, `IsCreatorOpen`, `ToIllenium`, `FromIllenium`, `PriceOf`, `CheckChange`.

## Shops

`americasm-clothing` uses the clothing and barber zones from `server.toml` `[shop_zones]` and the
extra shops in its `shared/config.lua` (a surgeon needs a spot there). Prices per piece, and
optional limits per shop kind, are in the same file. Exports: `GetShops`, `AddShop`, `EnterShop`.

Characters on a game character model (not one of the Creator's player bodies) keep their look:
the shop says so instead of opening.

## FiveM scripts

`americasm-appearance` provides `illenium-appearance` and `fivem-appearance`, so qb-clothing
style scripts that call those exports work; see [FIVEM_READINESS.md](FIVEM_READINESS.md).
Client scripts change a player's look through the server, which allows it per the convar
`appearance_client_changes`:

- `auto` (default): allowed unless `americasm-character-creator` runs (a roleplay server keeps
  looks to shops);
- `true` / `false`: always / never;
- ACE `americasm.appearance` always allows it for that player.

Not available: head blend, face features, eye colour and tattoos (the game's player bodies have
none yet), textures (each piece is its own entry), and masks, bags or body armour as clothing.
