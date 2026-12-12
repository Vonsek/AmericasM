# example-race

Copy this directory into the test server's resource folder. Add `ensure example-race` to `server.cfg`.

Run `/race start` to move to the start. Follow the blip through Back Alley, Roadside Lot, Medical Standby and Harbor Depot in order. The server checks your position against `shared/track.lua`.

Have a second player start and run `/race cancel`. Only their blip should clear. Finish the route and check `/race top` for your time in whole seconds. The five best runs last until the resource stops.
