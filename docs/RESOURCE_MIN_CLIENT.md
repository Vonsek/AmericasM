# Spec: resources that need a newer client (plan F3)

Status: spec. Building it belongs to the scripting stream.

## Manifest keys

`resource.toml`:

```toml
min_client = "4.0.0"     # AmericasM release the client must run
client_api = 2           # or: the client's script API level (ClientEnv.script_api)
on_old_client = "skip"   # "skip" (default) | "refuse"
```

`fxmanifest.lua`: `americasm_min_client '4.0.0'`, `americasm_client_api '2'`,
`americasm_on_old_client 'skip'`.

Either key alone is enough. When both are set, both must hold.

## What the server does

The server knows each client's release from `__americasm:lmp3:build` and its API
level from `__americasm:lmp3:env` (see [COMPATIBILITY.md](COMPATIBILITY.md)). A
client that sent neither within 10 seconds counts as the oldest build.

- `skip`: the resource is not sent to that client. The server console prints once
  per resource and player: `resource <name> needs AmericasM <ver> (player <id> has <ver>), not sent`.
  Server scripts can ask `GetPlayerBuild(src)` and act on it.
- `refuse`: the player is refused at join with
  `This server needs AmericasM <ver> or newer for <resource>. Update the launcher and join again.`

## import-fivem

When `import-fivem` converts a resource that calls a native added in a newer
client API level, it writes `client_api = <that level>` into `resource.toml`.

## Tests

- A resource with `min_client = "4.0.0"` is not sent to a 3.5 test client, with
  the console line above, and is sent to a 4.0 client.
- With `on_old_client = "refuse"`, a 3.5 client is refused with the message above.
