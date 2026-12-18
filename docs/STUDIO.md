# Studio: build the world in game

`americasm-studio` lets builders place props and cars, lay out race tracks and publish them for
everyone, without writing a script.

## Turn it on

1. Add `americasm-studio` to `enabled_resources` (it needs `americasm-lib` and `americasm-vehicles`).
2. Give builders the permission, for example in `server.cfg`:
   `add_ace group.admin studio.edit allow`
3. In game, type `/studio`.

## Building

- **New scene** or **New race**, then pick something under **Add** and click the spot on the
  ground where it should go (within 120 m of you). **In front of me** puts it 3 m in front of you
  instead, **Esc** cancels.
- Drag a placed object with the left mouse button to move it; it lands where you let go.
- **F** (with the panel open) switches to a free camera: **W/A/S/D** fly, **Space** and **C** go
  up and down, **Shift** is faster, hold the right mouse button to look around. The camera stays
  within 110 m of you. **F** or **Esc** brings the normal camera back.
- **Insert** switches the mouse between the panel and walking. Walk to a spot, then use
  **Bring here** to move the selected object in front of you.
- Move the selected object with the arrow keys (relative to where you look), **Page Up/Down**
  for height, **Q/E** to turn, or type exact numbers. **Ctrl+D** copies, **Delete** removes,
  **Ctrl+S** saves.
- While building you are in your own world: nobody sees the draft.
- A model that doesn't exist in the game shows "Not shown" in the list.

## Races

On the **Race** tab, stand where a car should start and press **Add start spot here** (it faces
the way you face), then drive the route and press **Add checkpoint here** at each point. The last
one is the finish. When you publish, the race shows up in the game modes menu (Page Up) and in the
vote as its own mode, if `americasm-gamemodes` runs. Each round plays in its own world and gets
its own copy of the scene's barriers and props, taken down when the round ends; these copies count
toward the published object limit.

## Publishing

**Publish** shows the scene to everyone and keeps it after a restart. **Save** on a published
scene updates it for everyone; leaving a published scene without Save throws the changes away, so
everyone keeps seeing the saved version. A published race saves only with at least 1 start spot
and 2 checkpoints. **Take down** removes it; a race that is being played right then leaves the
game modes when that round ends. One builder works in a scene at a time, and nobody can build
while in a game mode round. Limits: 500 objects per scene and 2,000
published objects in total (`shared/config.lua`); the server's own object limit also applies.
The server shows at most 64 props within 160 m of any point in one world. Studio warns you when a
spot holds more; spread them out, or the extra ones do not appear.

Scenes are saved in the server database (the resource's key-value store).

## Coming next

Export as a standalone resource is not there yet. The Add list holds game props that were
checked in game, see [Placeable props](game/PLACEABLE_PROPS.md).
