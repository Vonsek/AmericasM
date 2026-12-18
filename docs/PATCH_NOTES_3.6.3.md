# AmericasM 3.6.3

## Players

- **Resource limit.** The client accepts up to 1024 resources (was 128) and 1 GB of downloads per join (was 256 MB), and logs anything it has to drop.
- **GPU hang on first load.** The story's screen fade-out runs as in 3.6.0 until the world is ready. Dropping it earlier was followed by a GPU device hang on some AMD cards.
- **Version notices.** After you join, you get one notice when your client is older than the server (and one when you or the server run an experimental build), shown once in the world after the character creator. Joining is never blocked.
- **Client outdated.** The "Client outdated" rejection now names the release you are running instead of a very old version.
- **NUI page errors.** A page whose `<style>` `@import` fails now names the URL that failed (#301).
- **Files with `@`, spaces or non-ASCII names.** NUI pages can now load such files.
- **Missing files.** A resource that every client would load with missing files (over the per-resource file limit) is refused with a clear error instead of failing for each player.
- **Signed resources with globs.** Signed resources that use globs or stream folders start again.
- **Chat.** Lines that start with `/` are never broadcast as public chat, and the NUI chat shows a notice when a command did not really run.
- **Economy.** The economy refuses offline player ids instead of creating ghost players, and keeps a dropping player usable for the drop event.
- **Admin.** Kick, ban, freeze and teleport need an online target, and `givecash` goes through the economy when it is started (and falls back if that fails).
- **Garage and cars.** The garage refuses a spawn while another car stands on the spot, and first tries nearby spots. `/dv` is throttled.
- **Inventory and core.** `asx-inventory` gives no access to containers without a character, and `asx-core` trusts only the shipped asx resources by name.
- **Stuck story death screen after joining.** A player whose first character was swapped in before the world was ready could be stuck on the story's death screen. That character is now treated as the old one, so the death sequence is dropped. The red death look also stops on a living player after the story's death sequence, whichever character reference it used.

## Server owners

- **Server update notice.** The server checks once at startup and then every 24 hours whether a newer stable release is out. While it is behind, the console and log warn on every check and the admin panel shows a banner with the release link. The running version always shows in the panel. It only informs: the server never downloads or installs anything.

## Resource developers

- **Globs in `nui.files` and `stream.assets`.** `resource.toml` now accepts `*`, `**` and `{a,b}` patterns in the NUI file list and the stream asset list too, the same as in the script lists.
- **File kinds and script order from `resource.toml`.** The client takes each file's kind and the script order from `resource.toml`, globs included. Stream globs skip scripts, executables and readmes like stream folders do.
- **FiveM conversion.** `ui_page` and `loadscreen` accept `./` and backslash paths. A converted FiveM resource follows later `fxmanifest.lua` edits and rebuilt web files until you edit its `resource.toml`.
- **Web panel.** Panel routes that change something now refuse the request (503) when the permission check cannot be reached. JSON escapes in panel keys and values are decoded, and duplicate action keys are rejected.
- **Full `resource.toml` reference.** `docs/RESOURCE_TOML.md` lists every key.

Everything from 3.6.2 is included.
