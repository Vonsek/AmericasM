# Game modes

`americasm-gamemodes` gives any server round-based game modes: **Race**, **Deathmatch** and
**Team Deathmatch**. Each round plays in its own world, so people in the open world never see it.

Turn it on with the **Game modes** choice in the setup guide (web panel or launcher), or add
`americasm-gamemodes` to `enabled_resources` (it needs `americasm-lib`).

## For players

- Press **Page Up** (or type `/modes`) to open the menu, then click a mode.
- `/play race`, `/play deathmatch`, `/play team_deathmatch` join from chat. `/leavegame` takes you back
  to where you were.
- A round starts when enough players have joined. After it: results, then a 15 second vote for the
  next round (click, or press 1-3).
- Dying in a round brings you back at a spawn after 3 seconds. No hospital.

## For server owners

All numbers are in `resources/americasm-gamemodes/shared/config.lua`, each with a comment:
menu key, countdown, vote length, which modes are in the vote (`playlist`), weapons handed out,
race cars, race tracks and deathmatch spawn points. Each vote offers 3 modes picked at random from
the whole playlist; races published in Studio join the playlist.

- `rewardPlaces = 3` fires `gamemodes:reward(playerId, place, modeId)` for the top 3, so your
  economy script can pay out. Only rounds with at least 2 players count, and only players who
  played them: in a race the ones who crossed the finish, in other modes the ones who scored.
  Late joiners waiting for the next round get nothing. A lobby where nobody played the round and
  nobody voted goes back to the open world. `rewardCash = { 500, 250, 100 }` pays cash directly when
  `americasm-economy` runs (off unless you add it).
- Admins with the ACE `gamemodes.admin` can end a round with `/endround`.
- Shooting modes hand out the `loadout` weapons and take them back after the round. A weapon the
  player already owned before the round (bought in a shop) stays theirs.
- Race checkpoints are checked on the server, in order, with a speed check (70 m/s in a straight
  line between checkpoints) and only from the racer's own race car while it exists: a teleport to
  the finish or a run on foot does not count.

## Make your own mode

Your mode only says what is special about it. Lobbies, countdown, scores, respawns, results
and the vote come from the kit. This is a whole "King of the Hill" mode:

```lua
-- resources/my-hill/server/main.lua   (resource.toml: dependencies = ["americasm-gamemodes"])
local HILL = { x = -5329.7, y = 3437.0, z = 67.0, radius = 12.0 }

exports["americasm-gamemodes"]:RegisterMode({
    id = "hill",
    label = "King of the Hill",
    description = "Stand on the hill. One point a second.",
    minPlayers = 2,
    maxPlayers = 12,
    durationSecs = 180,
    usesWeapons = true,     -- hand out the configured loadout
    pointsPerKill = 0,      -- kills don't score here
})

local timer = 0
OnTick(function(dtMs)
    timer = timer + dtMs
    if timer < 1000 then return end
    timer = 0
    for _, pid in ipairs(GetPlayers()) do
        local lobby = exports["americasm-gamemodes"]:GetPlayerLobby(pid)
        local info = lobby and exports["americasm-gamemodes"]:GetLobby(lobby)
        if info and info.mode == "hill" and info.state == "running" then
            local x, y = GetPlayerCoords(pid)
            if x and math.sqrt((x - HILL.x) ^ 2 + (y - HILL.y) ^ 2) <= HILL.radius then
                exports["americasm-gamemodes"]:AddScore(lobby, pid, 1)
            end
        end
    end
end)
```

Add `"hill"` to `playlist` in the config to put it in the vote.

### Mode fields

| Field | Meaning |
| --- | --- |
| `id`, `label`, `description` | Name in code, name on screen, one line for the menu. |
| `minPlayers`, `maxPlayers` | The round starts at `minPlayers`; a lobby holds up to `maxPlayers`. |
| `durationSecs` | Round length (30-3600). |
| `teams = true` | Red against blue, balanced at the start; team scores add up. |
| `scoreLimit` | First player (or team) to reach it wins at once. |
| `pointsPerKill` | Points for a kill (no points for team kills). |
| `usesWeapons`, `loadout` | Hand out weapons at start and respawn (`loadout` overrides the config). |
| `spawns` | `{ {x, y, z, heading}, ... }`. Players spawn at the one farthest from others. |
| `goalText` | Short line under the mode name in the HUD. |
| `earned(lobby, playerId)` | Optional: true when the player earned a reward this round (default: scored above 0). |
| `active(lobby, playerId)` | Optional: true when the player took part this round (default: scored or killed). |

### Events (server)

`gamemodes:roundStarted(lobbyId, modeId, players)`, `gamemodes:playerJoined(lobbyId, playerId)`,
`gamemodes:playerLeft(lobbyId, playerId)`, `gamemodes:playerKilled(lobbyId, victimId, killerId)`,
`gamemodes:roundEnded(lobbyId, modeId, ranking)`, `gamemodes:reward(playerId, place, modeId)`.

### Exports

Server: `RegisterMode`, `AddScore`, `EndRound`, `GetLobby`, `GetPlayerLobby`, `JoinMode`,
`LeaveLobby`, `ListModes`, `RegisterRaceTrack`, `RemoveMode`. Client: `OpenMenu`, `IsInRound`. See
`resource.toml` for arguments.

`RemoveMode` takes a mode out of the menu and the vote at once and sends players waiting for it
back to the open world. A round of it that is on plays to the end; the mode (and a Studio race's
track) goes when that round is over, and the call returns `true, "queued"`.

Each player's state bag `gamemode:round` holds their lobby id while they are in a round world
(`false` otherwise). `americasm-death-respawn` skips its hospital respawn for these players.
