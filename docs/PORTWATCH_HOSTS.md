# PortWatch host compatibility checks

The [PortWatch Lab](https://portwatch-vi.xyz/lab/) snapshot of 13 December 2026 has
95 entries. Five lack a repository link and two point to the same repository.
Of 89 distinct repositories, 55 supplied a recognizable Run command and paired
data and cache settings. The remaining 34 need further verification.

## How to read the results

The table describes source code. The Windows executable names follow Cargo targets.
A package may rename them, omit them or ship a different build. The links point to
the inspected source paths on moving branches. The last column identifies the
first ten hex digits of the CLI source file's Git blob. For unresolved entries
the link points to the repository when available.

The [offline regression test](../apps/americasm-installer/tests/portwatch_compat.rs)
uses 23 combinations of names, environment prefixes, budget options and mod
markers. It builds synthetic program files in the install root and in `bin`, then
checks both console modes, game arguments, multiplayer paths and shared cache paths.
Run it with `cargo test --locked --offline -p americasm-installer --test portwatch_compat`.

A row with an executable means the launcher inputs have a fixture. No row certifies
that a distributed binary runs, loads AmericasM, renders correctly or joins a server.
The game target is still `game_scarlett_master.exe`. The table includes Linux projects
for source comparison only. This installer targets Windows.

- All matched Run commands expose `--execute` and `--console`. The budget column
  indicates whether Run also declares `--stream-budget`. The launcher inspects
  local markers and keeps existing budget handling for larp.exe and vodka.exe.
- The prefix identifies the environment variables for data and cache paths. These
  are independent of mod loading. For example, [ReVIctory](https://github.com/ReTerryDavis/ReVIctory/blob/main/apps/victory/src/mods.rs)
  has a separate opt-in. The launcher does not turn on unrelated mods automatically.
- Before marking a release compatible, record the exact build, graphics card and
  driver. Test a cold and warm launch, Quick Play after restart, successful client
  loading, a server join and a reconnect. Check single-player files before and after.
  For [issue 35](https://github.com/Vonsek/AmericasM/issues/35), compare the same
  AMD machine with and without AmericasM on [4.6.1](https://github.com/iceboerg00/larp-amd/blob/amd-4.6.1/apps/larp/src/main.rs)
  and [4.7.3](https://github.com/iceboerg00/larp-amd/blob/amd-4.7.3/apps/larp/src/main.rs).
  Preserve the user's caches during diagnosis.

## Source inventory

| Lab entry | Windows name or status | Prefix | Budget | CLI blob |
| --- | --- | --- | --- | --- |
| [Project-Kovak](https://github.com/wagnur/Project-Kovak/blob/main/apps/kovak/src/main.rs) | `kovak.exe` | `KOVAK` | Yes | `98d2090195` |
| [vcrr](https://github.com/sh4rron/vcrr/blob/main/apps/vcrr/src/main.rs) | `vcrr.exe` | `VCRR` | Yes | `67512e0abd` |
| [Palmline](https://github.com/DismalWraps/Palmline/blob/main/apps/palmline/src/main.rs) | `palmline.exe` | `PALMLINE` | Yes | `9fad93bbd0` |
| [vodka-rdna](https://github.com/VGLALALA/vodka-rdna/blob/main/apps/larp/src/main.rs) | `vodka.exe` | `LARP` | Yes | `d8a94aaa7f` |
| [VI-AIO](https://github.com/elaaabozak/VI-AIO) | Unverified | — | — | — |
| [larp-amd-rdna1](https://github.com/my-git-mirrors/larp-amd-rdna1/blob/rt-off/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `c197318446` |
| [clancy-larp](https://github.com/ka1qux/clancy-larp/blob/main/apps/clancy/src/main.rs) | `clancy.exe` | `CLANCY` | Yes | `6f42f54af1` |
| [Boxon](https://github.com/CaullenOmdahl/Boxon/blob/main/apps/boxon/src/main.rs) | `boxon.exe` | `BOXON` | No | `16cacb35b2` |
| [nocx](https://github.com/wtalal7025/nocx) | Unverified | — | — | — |
| [bandaid](https://github.com/dasidk/bandaid/blob/main/apps/larp/src/main.rs) | `bandaid.exe` | `LARP` | Yes | `2ffb1c7c71` |
| [ravana](https://github.com/iamsandakelum/ravana) | Unverified | — | — | — |
| [LimberDev-main](https://github.com/rxmanocontact-del/LimberDev-main/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `54eb66a28c` |
| [larp-amd-rx6000-21x9-custom](https://github.com/Jarvis-69/larp-amd-rx6000-21x9-custom) | Unverified | — | — | — |
| [vodka](https://github.com/skuza-oss/vodka/blob/main/apps/larp/src/main.rs) | `vodka.exe` | `LARP` | Yes | `4b41f53890` |
| [port-gellhorn](https://github.com/luannzin/port-gellhorn) | Unverified | — | — | — |
| [vigilante](https://github.com/vi-gilante/vigilante/blob/main/apps/vigilante/src/main.rs) | `vigilante.exe` | `VIGILANTE` | Yes | `70978e8cdb` |
| [kestrel-next](https://github.com/niansi12580/kestrel-next/blob/main/apps/kestrel-next/src/main.rs) | `kestrel-next.exe` | `KN` | Yes | `36c0a36a21` |
| [thanos-larp](https://github.com/LovelyCrybaby/thanos-larp) | Unverified | — | — | — |
| [Port.live](https://github.com/t11248729-crypto/Port.live/blob/main/apps/port/src/main.rs) | `port.exe` | `PORT` | Yes | `0fc3db97ef` |
| [larp-xmem](https://github.com/DekompileDisDih/larp-xmem) | Unverified | — | — | — |
| [sixmoon2](https://github.com/srmooon/sixmoon2) | Unverified | — | — | — |
| [ProjectMattia](https://github.com/wehatemattia/ProjectMattia/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `c197318446` |
| [Kestrel](https://github.com/AGVibecoder/Kestrel/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `54fe3bb74a` |
| [DelusionFix](https://github.com/DelusionalWizard/DelusionFix) | Unverified | — | — | — |
| [MiniXS](https://github.com/Androtim/MiniXS/blob/main/apps/larp/src/lib.rs) | `MiniXS.exe`, `larp.exe` | `LARP` | Yes | `358d28cb67` |
| [GTA-VI-PORT-LATOR](https://github.com/liam281648-web/GTA-VI-PORT-LATOR) | Unverified | — | — | — |
| [Flint-VI](https://github.com/VexFlint/Flint-VI/blob/main/apps/larp/src/main.rs) | `flint-vi.exe` | `LARP` | Yes | `c113e5f0cb` |
| [Smoothlarp](https://github.com/a76374915-coder/smoothlarp/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `0a9bd71eaa` |
| Gimmzy | No repository listed | — | — | — |
| [larp-amd](https://github.com/iceboerg00/larp-amd/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `d533eb9a60` |
| [VIctory-SandBar](https://github.com/SandBar-developer/VIctory-SandBar/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `cf0c505c63` |
| [LarpCity](https://github.com/larpcity/larp/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `c113e5f0cb` |
| [JustCity](https://github.com/JustNowaa/JustCity/blob/main/apps/darner/src/main.rs) | `darner.exe` | `DARNER` | No | `c91ae45a12` |
| [K0rruptt](https://github.com/Korruptt-cd/K0rruptt/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `577c26905b` |
| [ctavi](https://github.com/hacktymusprime/ctavi/blob/main/apps/ctavi/src/main.rs) | `ctavi.exe` | `CTAVI` | No | `a043c2085a` |
| [VIvid-8GB](https://github.com/Awakelol/VIvid-8GB/blob/vivid/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `698b59532f` |
| [fatality](https://github.com/MiguelSilva34/fatality/blob/main/apps/victory/src/main.rs) | `fatality.exe` | `VICTORY` | No | `40768dcff5` |
| [DarlingLucia](https://github.com/Praisser/DarlingLucia/blob/main/apps/larp/src/lib.rs) | `DarlingLucia.exe`, `larp.exe` | `LARP` | Yes | `9eca13ed03` |
| [ReVive](https://github.com/VictoryX-dev/Revive) | Unverified | — | — | — |
| [victory-rx580](https://github.com/bymsec/victory-rx580/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `5912479d5e` |
| [victory-sauque1](https://github.com/xavisauque1/victory-sauque1/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `ed6e2dc14f` |
| [kilo-nvidia](https://github.com/Kiloutre/kilo-nvidia/blob/master/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `e0d2fd51be` |
| [victory-bogdy](https://github.com/ByBogdy/victory-bogdy) | Unverified | — | — | — |
| [VIctory-xmem](https://github.com/lobomfz/VIctory-xmem/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `ff8ec02f4b` |
| [godfather](https://github.com/sidrxd/godfather/blob/main/apps/godfather/src/main.rs) | `godfather.exe` | `GODFATHER` | Yes | `0b4cb6a922` |
| [RadeonVI](https://github.com/Andbal23/RadeonVI/blob/feat/linux-amd-perf/apps/larp/src/main.rs) | `vodka.exe` | `LARP` | Yes | `e9c1f90640` |
| [hyperport](https://github.com/mr-zetra/hyperport) | Unverified | — | — | — |
| [delphinium](https://github.com/ranunculoideae/delphinium) | Unverified | — | — | — |
| [Larxing](https://github.com/LarxGames/Larxing) | Unverified | — | — | — |
| [sixmoon3](https://github.com/srmooon/sixmoon3) | Unverified | — | — | — |
| [hako](https://github.com/hako6998/hako/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `d229740744` |
| [larp-nomesh-patch](https://github.com/cgz12345/larp-nomesh-patch) | Unverified | — | — | — |
| [tequila](https://github.com/neon-agi/tequila/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `2e4958a4b4` |
| [miamiVice](https://github.com/arshiatxd/miamiVice/blob/main/apps/mivc/src/main.rs) | `MiamiViceRuntime.exe` | `MIVC` | Yes | `64d51c16cf` |
| [Orla](https://github.com/patife99/Orla) | Unverified | — | — | — |
| [ReVictory-RT](https://github.com/Nesyth/ReVIctory-RT/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `60fc70654d` |
| [hoopee-basado-en-victory](https://github.com/josebas33223/hoopee-basado-en-victory/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `1a7a47520a` |
| [Launcher-AnizZ](https://github.com/anizz123/Launcher-AnizZ) | Unverified | — | — | — |
| [VIctory-Nvidia-Fire](https://github.com/HmzMoha/VIctory-Nvidia-Fire/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `b7ee76fd7b` |
| [VIctory-INTEL](https://github.com/djesseazy/VIctory-INTEL/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `b7ee76fd7b` |
| Darner | No repository listed | — | — | — |
| [victory-amd-xen](https://github.com/GeoKuz/victory-amd-xen/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `4e3a69bb33` |
| [Arbor-mix](https://github.com/0Arbor0/Arbor-mix) | Unverified | — | — | — |
| [VIctory-xmem-cadyx](https://github.com/Xayia/VIctory-xmem-cadyx/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `2b214a9e44` |
| [VIctory-Hydra](https://github.com/ToLIManl/VIctory-Hydra/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `b4a45dc4e9` |
| [LINUX-NVIDIA-VI](https://github.com/kc01-8/LINUX-NVIDIA-VI/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `1d739aadcf` |
| [ReVictory-RDNA3](https://github.com/VGLALALA/ReVictory-RDNA3) | Unverified | — | — | — |
| [LinkoArts-build](https://github.com/linkoovosh/LinkoArts-build/blob/larp/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `265bf723a7` |
| [blackbebec](https://github.com/fxceless/blackbebec) | Unverified | — | — | — |
| [longroad](https://github.com/Lesloo/longroad/blob/main/apps/longroad/src/main.rs) | `longroad.exe` | `LONGROAD` | No | `227135d3a2` |
| [HITMAN-V7](https://github.com/composerdemon-design/HITMAN-V7/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `9707d1214f` |
| [VIctory-LITE](https://github.com/vix0e0e/VIctory-LITE/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `57340f4596` |
| [IVlime-1.0](https://github.com/spwebfamily-crypto/IVlime-1.0/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `a5446d6e8e` |
| [Valhalla-xmem](https://github.com/Skrills68/Valhalla-xmem/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `2b214a9e44` |
| [VKtory](https://github.com/vktory6/VKtory) | Unverified | — | — | — |
| [Leila](https://github.com/tshadofr/Leila) | Unverified | — | — | — |
| [VIctory-8GB](https://github.com/warpGTAIV/VIctory-8GB) | Source unavailable | — | — | — |
| [kuma](https://github.com/klong4/kuma) | Unverified | — | — | — |
| [sixmoon](https://github.com/srmooon/sixmoon/blob/main/apps/sixmoon/src/main.rs) | `sixmoon.exe` | `SIXMOON` | No | `41f3256fd7` |
| [LINUX-NVIDIA-VI (victorynvidialinux)](https://github.com/kc01-8/LINUX-NVIDIA-VI/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `1d739aadcf` |
| [mandy](https://github.com/ProjectLeonida/mandy) | Source unavailable | — | — | — |
| [ReVIctory](https://github.com/ReTerryDavis/ReVIctory/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `0ec16f0a04` |
| [vesper](https://github.com/monte-alt/vesper) | Unverified | — | — | — |
| [Northstar](https://github.com/Zetsukae/Northstar) | Unverified | — | — | — |
| Whiplash-NVIDIA | No repository listed | — | — | — |
| Whiplash-AMD | No repository listed | — | — | — |
| Whiplash | No repository listed | — | — | — |
| [NVIctory](https://github.com/n-romanovich/NVIctory/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `a8416f2065` |
| [RAZDA4A-XEN](https://github.com/crossducking/RAZDA4A-XEN) | Source unavailable | — | — | — |
| [VIctory-NVIDIA-HWRT](https://github.com/Leslie-d-a/VIctory-NVIDIA-HWRT) | Source unavailable | — | — | — |
| [Eikkapine's AMD Victory Build](https://github.com/eikkapine/victory-amd) | Unverified | — | — | — |
| [SlaktarnVI](https://github.com/Slaktarn700/SlaktarnVI/blob/main/apps/larp/src/main.rs) | `larp.exe` | `LARP` | Yes | `0a9bd71eaa` |
| [foxhound](https://github.com/readmet3xt-lab/foxhound/blob/main/apps/victory/src/main.rs) | `victory.exe` | `VICTORY` | No | `ef61a7598a` |
| [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) | Source unavailable | — | — | — |
| [DexNom](https://github.com/DexNom/VIctory) | Source unavailable | — | — | — |

## Added 17 December 2026

| Lab entry | Windows name or status | Prefix | Budget | Notes |
| --- | --- | --- | --- | --- |
| [Kelvaroq](https://github.com/fablinoo/kelvaroq) 0.3.1-test.46 | `native\kelvaroq-engine.exe` | `KELVAROQ` | No | Loads only `.dll` mods from `%LOCALAPPDATA%\Kelvaroq\mods` named in `KELVAROQ_MODS`; the launcher installs `americasm.dll` there and sets the list |
| [Yotikz](https://github.com/Kosko4578/yotikz) v2.13 | `bin\yotikz.exe` | `YOTIKZ` | No | Loads `.dll`/`.asi` from `<root>\mods`, one folder above `bin` |

Both take the same `run <exe> --console <x|s> --execute -- <args>` line as larp, so
they use built-in profiles. Older Kelvaroq launchers name the engine `victory.exe`.
Neither has been tested in game yet.

