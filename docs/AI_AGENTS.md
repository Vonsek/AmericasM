# Building with AI agents

AmericasM's documentation and API reference can be read by an AI coding assistant (Claude, ChatGPT, Cursor, Copilot and similar) as easily as by a person. This page lists the files an assistant should read, a starter prompt, and the rules that keep its output correct.

Everything here is generated from the engine's own tables, so it matches the build you run.

---

## Files for assistants

| File | Use it for |
|---|---|
| `llms.txt` | The short index: one line for every guide and machine-readable file. Give an assistant this first. |
| `llms-full.txt` | Every guide and the whole API reference in one text file. For assistants that can take a lot of text at once. |
| `<page>.md` | The same guide as each HTML page, as plain Markdown (for example `modding-sdk.md`). |
| `americasm-api.json` | Every function, event, resource export and named native, with its maturity level. For tools and agents that look names up. |
| `AGENTS.md` (SDK) | Rules for assistants that work inside the SDK folder or the `@americasm/types` package. |
| `AGENTS.md` (resource) | Written into every resource that `americasm-cli new` creates. It tells the assistant how this resource is laid out and what to run before it says it is done. |

On americasm.tech the index is at `https://americasm.tech/llms.txt`. In a repository checkout, run `tools/build-ai-docs.sh` to write all of the files to `target/ai-docs/`.

---

## API maturity

Not everything with a name has been checked in the game. Every entry in `americasm-api.json` has a `maturity` field:

| Level | Meaning |
|---|---|
| `implemented` | Part of the engine's scripting table, with a signature, a description and a test. Use it. |
| `mapped` | A named game native: the hash is mapped and the call runs, but its behaviour is not checked against FiveM. Test it in the game before you rely on it. |
| `partial` | Works for the common case. The note says what is missing. |
| `untested` | Exists, but nobody has checked it in the game yet. |
| `stub` | Accepted so that converted FiveM scripts load, but it does nothing. |

An entry with a `note` has a limit worth reading before you use it.

---

## Starter prompt

Paste this at the start of a session, or save it as the project instructions of your assistant:

```text
You are helping me write a resource for an AmericasM server (a multiplayer mod for GTA IV).
Read https://americasm.tech/llms.txt first, then only the pages you need.

Rules:
1. Use only functions, events, exports and natives that exist in americasm-api.json.
   If a name is missing there, say so and ask; do not guess from FiveM or from memory.
2. Check "maturity" before using a name. Prefer "implemented". Tell me when you use
   "mapped", "partial", "untested" or "stub", and why.
3. Check "side": client names never run in server scripts and the other way round.
4. Do not invent event names or payload shapes. Built-in events are in the "events" list.
   Your own events must start with the resource's name, for example myres:buy.
5. Never trust the client. Check every value a client sends to the server, and keep money,
   items and permissions on the server.
6. Ask for the least permission that works: ACE permissions in server.cfg, and only the
   scripts, files and dependencies in resource.toml that the resource uses.
7. Run `americasm-cli validate <resource>` and `americasm-cli test <resource>` and report
   what they print. Say clearly when something could not be tested in the game.
8. Do not edit generated files (sdk/*.lua, americasm.d.ts, API.g.cs, americasm-api.json).
```

---

## Rules in more detail

**Look names up, do not recall them.** FiveM has thousands of functions and AmericasM implements part of them, some with different behaviour. A name that is in FiveM's documentation but not in `americasm-api.json` may still exist as a compatibility function; check [FiveM compatibility](./FIVEM_READINESS.md) or run `americasm-cli import-fivem <folder> --dry-run --report` to see which names a resource needs and which are missing.

**Do not invent events.** The built-in events are listed with their parameters. If you need a new one, define it in your own resource with a prefixed name and register it with `RegisterNetEvent` when a client may send it.

**Least permission.** A resource should declare only the scripts it runs, the files it ships and the resources it depends on. Commands that change other players, money or the server need an ACE check (`IsPlayerAceAllowed`) on the server, not a check in the client script.

**Say what was tested.** `americasm-cli test` runs the resource's headless tests. It cannot show that a menu looks right or that a vehicle spawns. An assistant should report what ran and what is left for the game.

**Keep generated files generated.** Change the source (the binding table in `crates/americasm-scripting`, a `resource.toml`) and run `tools/gen-api.sh`.

---

## For maintainers

- `tools/build-ai-docs.sh` builds the site, `llms.txt`, `llms-full.txt` and `americasm-api.json` into `target/ai-docs/`.
- `docs/ai/maturity.txt` holds the levels that differ from the default (one line each). The generator fails if a line names something that is not in the API, so the list cannot go stale unnoticed.
- `tools/gen-api.sh --check` (run by CI) fails when `americasm-api.json` or the SDK `AGENTS.md` is out of date.
