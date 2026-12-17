# Compatibility

AmericasM runs on more than one host program, more than one game build and two
console modes. This page says what works today, what is only expected to work and
how a server owner controls who may join.

## What the client reports

After the normal HELLO, every 4.0 client sends one environment description on the
event `__americasm:lmp3:env`. Older servers ignore it. The description holds:

| Field | Example | Where it comes from |
| --- | --- | --- |
| Console mode | `Series X`, `Series S`, `?` | Title flag signature, host arguments, host config, `AMERICASM_CONSOLE` |
| Host | `larp`, `vodka`, `kelvaroq`, `yotikz` | Host program name, family and version |
| Game build | `1.0.2.1` or `sha256:<16 hex>` | Launcher fingerprint, else the PE header table |
| OS | `Windows 11 26100`, `Wine 10.0`, `Proton` | Windows version API, Wine/Proton markers |
| Signature coverage | `critical 13/13` | Signatures that resolved at attach |
| Script API level | `2` | Client build |

No computer name, user name or path is sent. The server logs the description once
per player (`client environment`) and keeps it for admin tools.

## Server rules

Servers accept every client by default. Add a `[compat]` table to `server.toml` to
narrow that:

```toml
[compat]
min_client_release = "4.0.0"     # older clients are refused with a clear reason
allowed_forks = []               # empty = every fork
allowed_hosts = []               # empty = every host program
blocked_hosts = []               # e.g. ["somefork"]
console_policy = "any"           # any | x | s (equal conditions for races)
title_policy = "warn"            # warn | require-known
```

A client that sends nothing within 10 seconds is treated as the oldest build. The refusal text names the rule that failed, for
example "This server needs AmericasM 4.0.0 or newer".

## Support levels

| Area | Level | Notes |
| --- | --- | --- |
| Windows 10 and 11, x64 | Supported | Tested in game |
| larp, vodka | Supported | Tested in game |
| Kelvaroq 0.3.1, Yotikz 2.13 | Launcher profiles, untested in game | Built-in profiles; not run in game yet |
| Other PortWatch hosts | Launcher fixtures | See [PORTWATCH_HOSTS.md](PORTWATCH_HOSTS.md) |
| A host release with catalog advice | Warned before Play | The launcher shows the reason (e.g. a broken mod loader) |
| Game build 1.0.2.1 | Supported | The only build known today |
| Unknown game builds | Warned | Launcher names the build; nothing is blocked |
| Series X mode | Supported | Default |
| Series S mode | Detected | Reported to the server; S dumps not verified |
| Linux (Wine/Proton) | Should work, unverified | See [LINUX.md](LINUX.md) |
| Steam Deck | Should work, unverified | Proton + Series S mode |
| macOS | No client | No host runs the game on macOS. Server and tools work |
| Windows on ARM | Not supported | Hosts are x64 only |
| Windows LTSC / N without WebView2 | Launcher needs WebView2 | Install the WebView2 runtime from Microsoft |
| Server on Linux x64 and arm64 | Built in CI | Smoke-tested on every push to dev |

## Updating compatibility data without a release

The launcher fetches two signed files on each update check from the `catalog`
release: `host-profiles.toml` and `title-builds.toml`, each with a `.sig` file.
A file whose signature does not verify against the release key is never written.
See [TITLE_UPDATE_RUNBOOK.md](TITLE_UPDATE_RUNBOOK.md).

## Host clashes

Some host programs patch the same game functions AmericasM hooks. AmericasM never
overwrites another program's patch: that one feature stays off and the diag log
gets a `host_conflict feature=<name> host=<host>` line. Send that line with your
bug report.

## Before a release

See [RELEASE_GATE.md](RELEASE_GATE.md).

