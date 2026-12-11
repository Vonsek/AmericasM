# Crossplay between AmericasM builds

Clients and servers built from different repositories, forks and release lines can share a
session as long as they run on the same game files. This page says what makes that work, what
used to break it, and the rules every wire change has to follow.

## What was checked

| Gate | State on 1.1.6, 2.0.0 and `feat/v3-dev` | Crossplay effect |
| --- | --- | --- |
| Outer frame (`LMP2` magic, frame version byte) | Identical | None |
| Inner header (`LMP1` magic, `PROTOCOL_VERSION = 2`) | Identical | None |
| Handshake transcript (binds protocol version and game build hash) | Identical constants | None by default; a fork that changes `DEFAULT_GAME_BUILD_HASH` needs `allowed_client_builds` on the server |
| Message tags, enum values, field layouts | Identical except one trailing byte on `WorldEnvState` (added in 2.0) | Broke 1.1.x clients on 2.0 servers, fixed here |
| Unknown message tag | Receiver dropped the packet without an ACK; the server also issued a strike | Any future message would stall a lane forever, or get a newer client kicked. Fixed here |
| Trailing bytes on a known message | Receiver rejected the packet | Any future appended field had the same effect. Fixed here |
| `NetEvent` names and State Bag keys | String keyed, new ones added every release | Unknown names are ignored, so additive |
| LMP3 capability bits | Negotiated after the handshake over `__americasm:lmp3:hello` / `ack` | Works; see burned bits below |
| Resource manifests | Sent by the server, verified by hash | The client runs whatever the server ships; no version coupling |
| `americasm-signatures.toml`, vehicle and ped catalogs | Client local, never sent or hashed into the handshake | None. Model ids travel as 64-bit hashes, not catalog indexes |
| Server browser and LAN discovery | No version field, no filtering | None |
| ASI release signature version | Checked by the installer only | None |

The baseline claim is tested: `crates/americasm-proto/tests/wire_golden.txt` holds the exact
bytes of every message, and the same test file passes unchanged on a 1.1.6 checkout.

## What this change adds

1. **Tolerant decoding** (`decode_packet_compat`). An unknown top-level message tag is reported
   as skipped instead of failing, and bytes after the last known field are ignored. The strict
   `decode_packet` is unchanged and still used by tests and tools.
2. **Reliable skip** (`ReliableChannel::on_receive_skipped_on_lane`). A skipped reliable message
   is acknowledged and its sequence consumed, so the lane keeps flowing. The server no longer
   strikes a client for an unknown tag. A known message that fails to parse is still an error
   and still a strike.
3. **Protocol version window** (`MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION`). Header and
   `Hello` checks use the window instead of strict equality. Both ends are `2` today.
4. **Build descriptor** (`BuildInfo`, event `__americasm:lmp3:build`). After `Welcome` the client
   sends its release, fork id, protocol window, implemented capabilities and
   `WIRE_SCHEMA_REV`. The server stores it, logs it, and answers with its own. Older peers
   never send or receive it and are treated as `BuildInfo::legacy()`.
5. **`WorldEnvState` back to the 1.1 layout** unless `enable_wanted_police` is set. The flag is
   written only when true and absent reads as false, which every 2.0 decoder already accepts.
6. **Frozen baseline** (`tests/wire_golden.rs`). Any edit that changes existing bytes fails CI.

## Rules for wire changes

- Do not bump `PROTOCOL_VERSION` for additive work. A bump is for a change an older peer cannot
  skip, and the old number must stay inside the supported window for at least one release.
- Never renumber, reuse or remove a tag, an enum value or a flag bit. Never reorder, resize or
  remove a field.
- A new message gets the next free tag and a new golden vector at the end of the file.
- A new field goes at the end of its message, is written only when set, and is read as optional.
- Before sending a new tag or field to a peer, check `BuildInfo::tolerates_unknown()` (schema
  rev 1 or later). Peers at rev 0, which is every build up to 2.0.0, reject it.
- Gate optional behaviour on a capability bit. Claim a new bit for every new behaviour.
- Prefer a `NetEvent` or a State Bag key over a new tag when the data is not hot-path: unknown
  names are already ignored by every released build.
- A fork sets its own `FORK_ID`. If it also changes the game build hash, servers list it in
  `allowed_client_builds`.

## Known limits

- **Burned capability bits.** 2.0.0 advertises `QUANTIZED_QUAT`, `OWNERSHIP_EPOCH`,
  `VOICE_DSP_META` and `ZSTD_FRAMES` without acting on them. A build that implements one of
  these must use a new bit. `Lmp3Capabilities::IMPLEMENTED` lists the two bits that are real.
- **1.1.x clients with wanted police on.** If a server sets `enable_wanted_police`, the extra
  byte is on the wire and 1.1.x clients stall their Events lane. Leave it off, or require 2.0+.
- **Builds up to 2.0.0 stay strict.** They cannot skip unknown tags, so new tags must stay
  gated on the descriptor for as long as those builds are allowed to connect.
- **Fork build hash on the client.** The server can allow several build hashes, but the client
  has no `multiplayer.ini` key for its own; a fork has to compile its hash in.
- **Script API level.** Server resources may call client natives an older ASI does not export.
  Nothing on the wire describes that yet; `BuildInfo.release` is the only hint.

## Crossplay across host runtimes (larp, CNF build, larp-dilih, VODKA, OceanDrive)

The host runtimes are separate projects that run the same game files. None of them contains any
networking for the title: multiplayer is entirely `americasm.asi` talking LMP2 to
`americasm-server`. So two players on different hosts are wire compatible by construction, as
long as both run an AmericasM build the server accepts. What differs per host is whether the mod
gets loaded at all and where saves go.

| Host | Program | Mods are read from | Extensions | Variables |
|------|---------|--------------------|------------|-----------|
| larp (upstream, CNF build, larp-dilih) | `larp.exe` | `<root>\mods`, `<exe dir>\mods`, `%LOCALAPPDATA%\larp\mods` | `.asi`, `.dll` | `LARP_*` |
| VODKA | `vodka.exe` | `<exe dir>\mods`, plus `LARP_MODS_DIR` | `.asi`, `.dll` | `LARP_*` |
| OceanDrive | `victory.exe` | `%LOCALAPPDATA%\victory\mods` only | `.dll` only | `VICTORY_*` |

All four share the command line `<host> run <title.exe> --execute [--stream-budget MB] -- <args>`.

### What was broken

1. The installer and both generated launchers only knew `larp.exe`. On VODKA and OceanDrive the
   folder check warned, and "Play" failed with "larp.exe not found".
2. The mod was only installed to `<root>\mods\americasm.asi`. VODKA with `vodka.exe` in `bin\`
   never reads that folder. OceanDrive never reads it either and ignores `.asi` files.
3. Multiplayer save isolation set `LARP_DATA_DIR` only. OceanDrive reads `VICTORY_DATA_DIR`, so a
   multiplayer session there would have written into the singleplayer save folder.
4. The mod resolved its own data folder from `LARP_DATA_DIR` only.
5. A server operator could not see which host a player runs, which is the first thing needed to
   triage a host-specific desync.

### What changed

- `apps/americasm-installer/src/host.rs`: one profile per host (program name, mods folder, file
  name, variable prefix), detection, and the launch environment. Pure path logic, unit tested.
- Install also places the verified mod where the detected host loads it
  (`bin\mods\americasm.asi` for VODKA, `%LOCALAPPDATA%\victory\mods\americasm.dll` for
  OceanDrive), with the signature profile beside it. No multiplayer marker is written there.
- `Play-AmericasM.cmd`, `bin\launch-americasm.ps1` and the silent launcher pick whichever host
  program is present and set that host's data, cache and frame-rate variables.
- The mod reads `VICTORY_DATA_DIR` when `LARP_DATA_DIR` is not set.
- The build descriptor carries the host runtime (record 6, left out when unknown). The server
  logs it per player: `americasm/2.0.0 on vodka proto 2..=2 ...`. Launchers set
  `AMERICASM_HOST`; without it the name comes from the program file name.

### Known limits

- Nothing here was run inside VODKA, OceanDrive or larp-dilih. The findings come from reading
  their sources; the loading path and launch environment are covered by tests with fake folders.
- The 56 signature patterns scan the title image, which is the same file under every host, but a
  host that maps or patches the image differently can still break a hook. That needs one live
  session per host.
- larp-dilih and the CNF build cannot be told apart from upstream larp by program name. Set
  `AMERICASM_HOST` in their launcher to label them.
- The D3D12 overlay hooks the host's swap chain. OceanDrive has its own renderer path and is the
  most likely place for an overlay difference.

## Supporting forks nobody listed

There are far more host forks than can be listed, so a host is resolved in three steps and the
first match wins (`apps/americasm-installer/src/host.rs`).

1. **Profile file.** `americasm-hosts.toml` in the install folder, or in
   `%LOCALAPPDATA%\AmericasM\`. No rebuild needed:

   ```toml
   [[host]]
   name = "myfork"
   exe = "myfork.exe"              # or a list of names
   env_prefix = "LARP"             # prefix of the host's variables
   mods_dir = '{exe_dir}\mods'     # or a list; {root} {exe_dir} {localappdata}
   mod_file = "americasm.asi"      # or "americasm.dll", or both in a list
   ```

   Only `exe` is required. The defaults are larp's.
2. **Built-in profiles** for larp, VODKA and OceanDrive. They are the same data as a profile
   file, kept in code only because they were verified against the sources.
3. **Detection by content.** Every fork keeps the variable scheme of its ancestor:
   `<PREFIX>_DATA_DIR` beside `<PREFIX>_CACHE_DIR`, with hundreds of `<PREFIX>_*` names in the
   program file. The installer reads the programs in `bin\` and in the folder itself, takes the
   one with the most such names (at least 24, which keeps launchers out), and uses its prefix.
   `<PREFIX>_NO_MODS` marks the folder-based mod loader of the larp line: the mod goes to
   `<root>\mods` and `<exe dir>\mods` as `.asi`. Without it the host is treated like OceanDrive:
   `.dll` in `%LOCALAPPDATA%\<prefix>\mods`, plus the folder copies in case the fork reads them.
   The real `larp.exe` on the test machine reads as prefix `LARP`, 501 names, folder loader.

Two safety nets cover a wrong guess:

- The launch environment always sets `<PREFIX>_MODS_DIR` to `<root>\mods`. Hosts that have that
  variable (VODKA and anything forked from it) load the standard copy whatever their layout.
- Only the first copy of the mod in a process starts (a named mutex per process id), so placing
  it in several folders or under both `.asi` and `.dll` cannot start it twice.

### Limits of the generic path

- A host that changed its command line (`run <exe> --execute -- <args>`) cannot be launched by
  our launcher. The mod still loads if the user starts the host their own way with
  `AMERICASM_MP=1` set.
- A host that renamed its data-dir variable to something not ending in `_DATA_DIR`, or dropped
  the cache-dir twin, is not recognised by content. It needs a profile file.
- A host whose mod loader reads neither the folders above nor a per-user folder named after its
  prefix needs a profile file with `mods_dir`.
- A host with no mod loader at all is not supported. Starting the mod without the host's help
  would mean injecting a DLL into the host process from our launcher. That is not built: it is
  the technique anti-virus tools flag first, and the installer forbids unsafe code on purpose.
- Detection reads program files but never runs them.
- `Play-AmericasM.cmd` and `bin\launch-americasm.ps1` are fallbacks that still try the three
  known program names. The generic resolution runs in `AmericasM-Setup.exe --launch`, which the
  `.cmd` uses first whenever it is present.
- Loading is not the same as working: hooks depend on how a host maps the title and drives
  D3D12. Each new fork still needs one live session.

## Hosts that are not larp forks, and hosts without a mod loader

Everything above still leans on something larp-shaped: a mod loader, or larp's variable names.
The last load path leans only on Windows.

**`crates/americasm-proxy`** builds `americasm_proxy.dll`, a pass-through library. A program that
imports `xinput1_4.dll` or `version.dll` takes the file of that name beside itself before the one
in `System32`. Copied there, the library

1. passes every call through to the real system library (loaded from the system folder by full
   path, with the same export ordinals as the real `xinput1_4.dll`), and
2. loads `americasm.asi` once, only when the launch set `AMERICASM_MP=1` / `CTA_MP=1`. In
   singleplayer it does nothing but pass calls through.

It injects nothing into another process and needs nothing from the host. It is the technique
the common ASI loaders use.

```
AmericasM-Setup.exe --install-proxy americasm_proxy.dll --target <host folder>
AmericasM-Setup.exe --remove-proxy --target <host folder>
```

The installer reads the host program's import table (and delay-load table), picks the name the
host really imports, and refuses to replace a file of that name that is not ours. Every D3D12
host with controller support imports `xinput1_4.dll`; the installed `larp.exe` does.

A host that is not of the larp line is described in `americasm-hosts.toml`:

```toml
[[host]]
name = "otherhost"
exe = "otherhost.exe"
launch_args = ["--game", "{game_exe}"]   # its own command line
data_env = ["OTHERHOST_SAVE_PATH"]       # variables it reads its save folder from
```

### What was checked, and what was not

- The built library was loaded in a throwaway process under both names: calls pass through
  (`GetFileVersionInfoSizeW` returns the real size, `XInputGetState` and ordinal 100 answer),
  the mod file is loaded with `AMERICASM_MP=1` and not without it.
- A renamed copy of the real `larp.exe` in a scratch folder is recognised by content, its
  imports are read, and the library is placed as `xinput1_4.dll` beside it.
- Not checked: a real session in any host through this path.

### Limits that remain

- **Singleplayer save isolation cannot be made host-independent.** Saves are written by the
  host on behalf of the title, to wherever the host decides. Without the host's data-dir
  variable (`<PREFIX>_DATA_DIR`, or `data_env` in a profile) a multiplayer session uses the
  singleplayer save folder. Detection by content finds that variable for the larp line; for
  anything else the profile must name it, and the launcher cannot know it is missing.
- The proxy path needs the host to import `xinput1_4.dll` or `version.dll`, or to load one of
  them by bare name later. A host that does neither needs another stand-in name added.
- The release pipeline does not sign or ship `americasm_proxy.dll` yet, so `--install-proxy`
  takes the file explicitly and it is not part of the signed install or of uninstall.
- The mod's hooks assume the title is mapped as one image the 56 signatures can scan, and a
  D3D12 swap chain for the overlay. A host that recompiles the title instead of mapping it, or
  renders through something else, can load the mod and still not work.
- Crossplay between hosts on the same server does not depend on any of this: the wire is the
  mod's own and is identical everywhere.

## Automatic install for every host

The loader no longer needs a flag, and a host nobody described no longer needs a profile line.

- **Resolution has a fourth step.** When no profile, built-in or content match is found, the
  largest program in `bin\` or the folder that imports Direct3D 12 or DXGI is taken as the host
  (`HostSource::Guessed`). Our own tools, launchers, installers and crash reporters are skipped.
- **The loader is part of the normal install.** `install_verified` and the online updater place
  `americasm_proxy.dll` beside the host program whenever the host is not known to load the mod
  itself (guessed hosts, detected hosts without a folder mod loader, profiles with
  `load = "proxy"`). It must come with `americasm_proxy.dll.sig.json`, signed with the release
  key, and is verified exactly like the mod. Uninstall removes it. `--install-proxy` stays for
  manual use.
- **The online updater now also writes the host copies** of the mod (`bin\mods`, per-user
  folder). Before, only a local install did.
- **Safe save folder by default.** When the host's save variable is not known, the launch sets
  `LOCALAPPDATA` and `APPDATA` for the host process to
  `<data-mp>\host-appdata\Local` and `\Roaming`. A host keeps its saves under those folders
  unless told otherwise, so multiplayer gets its own. The user's real folders are untouched.
  The profile file is only an override now (`data_env`, `env_prefix`).
- **Release workflow** builds `americasm-proxy` and puts `americasm_proxy.dll` in the zip.

### What the release owner still has to do

Sign `americasm_proxy.dll` with the release key, the same way as `americasm.asi`, and upload
`americasm_proxy.dll` and `americasm_proxy.dll.sig.json` as release assets. Signing is not in
the workflow for any file today. Without the signature the installer skips the loader and
everything else installs as before.

### Limits of the automatic path

- Moved per-user folders also move the host's own settings and shader cache, so the first
  multiplayer launch on an unknown host compiles shaders again and starts with default settings.
- A host that keeps saves beside its program, in Documents, or in Saved Games is not covered by
  the moved folders. It needs `data_env` in a profile. The launcher cannot detect this case.
- A guessed host is launched with larp's command line. If it takes another one, the launch
  fails at once with the host's own error and a profile with `launch_args` fixes it.
- The guess can pick the wrong program in a folder that holds several Direct3D programs. A
  profile naming `exe` overrides it.

### Signing in the release workflow

The Windows packaging step signs `americasm.asi`, `americasm_proxy.dll`,
`americasm-signatures.toml` and `AmericasM-Setup.exe` with `americasm-sign` when the repository
secret `AMERICASM_RELEASE_SIGNING_KEY_B64` (base64 of the key file) is set, and uploads the
`.sig.json` sidecars. Without the secret the step is skipped and signing stays offline, as it
was. Putting the release key in a repository secret is a decision for the release owner: it
trades an offline key for automatic signing.
