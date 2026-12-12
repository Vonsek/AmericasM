# AmericasM 1.2.0

An update to 1.0.0. Setup and the auto-update install it in place; your character, settings and player ID stay. Players on 1.0.0 who have not updated yet can still join 1.2.0 servers, and 1.2.0 players can join 1.0.0 servers. There was no separate 1.1.0 release: its changes are in 1.2.0.

## Players

- **Joining.** The last loading step now says "Entering the world" instead of the name of a place in the game.
- **Your own name on the pause map.** Rest the map cursor on your own arrow and your name shows in a small card beside it.
- **Chat stays with its server.** When you switch servers, the old server's chat is cleared instead of following you to the new one.
- **Jobs are kept.** The job you pick (for example Parcel Delivery, then `/duty` to start) at the Job Center (or with `/setjob`) is saved and is still yours after the server restarts. Duty, route progress and cooldowns still start fresh each time you join.
- **Eating and healing.** `/use <item>` eats water and food or uses bandages and first aid kits. It does nothing at full health or while you are downed, and the item is only taken when it heals you.
- **Harbor Burger.** Buying a burger used to take the money and give nothing. You now get the burger in your inventory.
- **Garage.** `/garage buy <model>` buys a car with money from your bank account and puts it in your garage with a new plate. Cars for sale: Sanchez 1,200, Sultan 2,500, Granger 3,000, Buffalo 3,500 and Comet 6,000. Take it out with `/garage spawn <plate>`. If the car cannot be registered, you get the money back.
- **Server list.** If the server list cannot be reached, the last list that loaded is shown with a banner saying it is offline.

## Server owners

- **Whitelist safety.** Changing a server's visibility in the setup wizard no longer turns the whitelist off. Only "public, whitelisted" turns it on.
- **Blank sandbox starts nothing.** `enabled_resources = []` in `server.toml` now really starts no resources. Before, it loaded every folder in `resources_dir`. Leaving the line out keeps the old behaviour (load every resource found).
- **Lua database writes.** Database writes from resources (`DbExecute`, transactions) get up to 250 ms instead of 25 ms, and a script is told the real outcome. Before, a busy server could report a failed write that had in fact been saved, so a script could refund a purchase the player had kept. Reads still get 25 ms.
- **`GetPlayerHealth`** in server Lua returns each player's real health. It used to return nothing.
- **Jobs, shops and garage resources.** The fixes listed under Players above are in `americasm-jobs-starter`, `americasm-inventory`, `americasm-shops` and `americasm-garage`. Copy the new `resources` folder over your old one to get them.
- **Backup and restore.** New guide in [SERVER_ADMIN_GUIDE.md](SERVER_ADMIN_GUIDE.md) (section 10): what to copy, how to restore into a new data folder, and a note for PostgreSQL. The backup path no longer starts with `\\?\` on Windows.
- **Hosting on a Linux VPS.** New guide [VPS_HOSTING.md](VPS_HOSTING.md): folder layout, ports to open, systemd services, health checks, backup and rollback.
- **Web panel.** Capacity gauges for players and entities, paged and filtered logs, and a report of which part of a slow server tick took the time.
- **`americasm-cli doctor`** checks a server's resources offline (manifests, names, file patterns) and lists what to fix.
- **Offline API reference.** A searchable reference for the Lua and TypeScript API can be built from the source, and new example resources show freeroam, a race and a courier job.
- **Anticheat.** An honest player is no longer snapped back once after every lag spike.
- **Security.** Fixes in the web panel (rate limits over IPv6, request bodies, upstream time limits), resource loading (links, shadowed files, very large patterns), the server list reader and voice.

## Known issues

The known issues of 1.0.0 still apply: the long first start on AMD graphics, the camera pointing down right after joining, and the game's dust effect on some clothes.
