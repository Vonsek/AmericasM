# Playing on Linux (Proton or Wine)

**Status: should work, unverified.** Nobody on the team plays on Linux yet. If you
do, please report what happens with the launcher's bug button; the report carries
your OS line (`wine <version>` or `proton`) so we can tell Linux reports apart.

## What should work

- Host programs that run the game under Proton or Wine (for example VIctory-xmem,
  LarpCity) load AmericasM the same way as on Windows: the mod goes in the host's
  `mods` folder.
- The mod reports `os = wine <version>` or `proton (wine <version>)` to the server.
- The dedicated server runs natively on Linux x64 and arm64 (see the release
  tarballs).

## What may break

| Part | Why | What to try |
| --- | --- | --- |
| Launcher UI | Needs WebView2 | Run `AmericasM-Setup.exe` inside the same Wine prefix as the host; install WebView2 there with `winetricks webview2` |
| In-game overlay | D3D12 through vkd3d-proton | Update Proton/vkd3d; report the GPU and driver |
| Voice | Capture device mapping | Pick the microphone in winecfg |
| Paths | `Z:\` drive letters | Keep the host and game inside the prefix's `C:` drive |

## Manual install

1. Install the host program in your Wine/Proton prefix as its own guide says.
2. Copy `americasm.asi` (or `americasm.dll`, as the host's profile in
   [PORTWATCH_HOSTS.md](PORTWATCH_HOSTS.md) says) and its `.sig.json` into the
   host's mods folder.
3. Add `AMERICASM_MP=1` and a separate data folder to the host's launch settings,
   so multiplayer never touches your single-player saves.
4. Start the host, then join a server from the in-game server list.

## Steam Deck

Same as above through Proton. Turn on Series S mode (the Deck has 16 GB shared
memory). Unverified.
