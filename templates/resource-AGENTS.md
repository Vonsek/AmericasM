# AGENTS.md

Instructions for AI coding assistants working on this AmericasM resource. People can read it too.

## Layout

- `resource.toml` is the manifest: name, version, dependencies and the list of scripts per side.
- `shared/` runs on both sides, `server/` on the server only, `client/` on the player's game only.
- A function or event that exists on one side does not exist on the other. Check the `side` of every name.
- `tests/` holds headless tests for `americasm-cli test`.

## Before you write code

1. Read https://americasm.tech/llms.txt, then only the pages you need.
2. Look every function, event and native up in `americasm-api.json` (or `sdk/americasm_natives.lua`). If it is not there, do not use it and do not guess: tell the user.
3. Check the entry's `maturity`. `implemented` is safe. For `mapped`, `partial`, `untested` and `stub`, tell the user and say what to test in the game.

## Rules

- Do not invent events or payloads. Name your own events with this resource's name first (`<resource>:<event>`).
- Never trust the client. Check every value it sends, and keep money, items and permissions on the server.
- Gate commands that affect other players, money or the server with an ACE check on the server (`IsPlayerAceAllowed`).
- Ask for the least access: list only the scripts, files and dependencies this resource uses in `resource.toml`.
- Keep per-tick work small. Do not poll in a tight loop when an event exists.
- Do not edit generated files (`sdk/*`, `*.g.cs`, `americasm-api.json`).

## Before you say it is done

Run both and report what they print:

```text
americasm-cli validate .
americasm-cli test .
```

State plainly what could not be tested without the game (menus, vehicles, cameras, anything a player sees).
