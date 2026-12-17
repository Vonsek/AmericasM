# Studio: build the world in game

`americasm-studio` lets builders place props and cars, lay out race tracks and publish them for
everyone, without writing a script.

## Turn it on

1. Add `americasm-studio` to `enabled_resources` (it needs `americasm-lib` and `americasm-vehicles`).
2. Give builders the permission, for example in `server.cfg`:
   `add_ace group.admin studio.edit allow`
3. In game, type `/studio`.

## Building

- **New scene** or **New race**, then pick things under **Add**. They appear 3 m in front of you.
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
vote as its own mode, if `americasm-gamemodes` runs.

## Publishing

**Publish** shows the scene to everyone and keeps it after a restart. **Save** on a published
scene updates it for everyone. **Take down** removes it. Limits: 500 objects per scene and 2,000
published objects in total (`shared/config.lua`); the server's own object limit also applies.

Scenes are saved in the server database (the resource's key-value store).

## Coming next

Placing with the mouse on the ground and a free camera come when the client gets the camera
and raycast functions (4.0 scripting work). Export as a standalone resource is not there yet.
