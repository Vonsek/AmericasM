# Script limits

<!-- Generated from crates/americasm-script-lua/src/limits.rs. Do not edit by hand: run `UPDATE_LIMITS_DOC=1 cargo test -p americasm-script-lua --test limits_doc_tests`. -->

Every limit a script can run into. Scripts read a value with `GetLimit("name")`. Slow scripts are warned, not stopped: only a call that runs for seconds is a runaway.

| Name | Value | Unit | When passed | Notes |
| --- | ---: | --- | --- | --- |
| `tick_warn` | 500 | microseconds | warning | A slower call logs a rate-limited `SCRIPT HITCH` line (once per 10 s per resource, repeats are counted). Nothing is stopped. |
| `runaway_server` | 5000000 | microseconds | resource stopped | One server call that runs this long is a runaway and is aborted; the resource is stopped after 3 runaways in 60 s. Server owners can change it with `[scripting] watchdog_hard_us` (2000 to 60000000). |
| `runaway_client` | 1000000 | microseconds | resource stopped | A client tick that runs this long (the game has frozen) is aborted. |
| `memory_warn` | 268435456 | bytes | warning | Lua memory of one resource; one `SCRIPT MEMORY` warning. |
| `memory_hard` | 1073741824 | bytes | script error | Lua memory of one resource; allocation fails with a memory error. |
| `string_pattern_input` | 65536 | bytes | script error | Input of `string.find/match/gmatch/gsub` with a pattern. Patterns that could backtrack for very long are also refused (2^30 worst-case steps). |
| `string_pattern_length` | 1024 | bytes | script error | Length of a Lua pattern. |
| `string_plain_input` | 65536 | bytes | script error | Input of `string.find(s, p, 1, true)`. |
| `string_rep_output` | 1048576 | bytes | script error | Result of `string.rep` and `string.gsub`. |
| `gsub_replacement` | 4096 | bytes | script error | One replacement string of `string.gsub`. |
| `event_payload` | 900 | bytes | dropped, with a warning | Client event payload on the wire (owned by the transport; larger payloads are logged with this limit's name). |
| `nui_message` | 65536 | bytes | script error | One NUI message as JSON. |
| `nui_callbacks_per_tick` | 8 | calls | dropped, with a warning | NUI callbacks handled per tick for one resource. |
| `nui_callbacks_per_vm` | 64 | handlers | script error | Registered NUI callbacks per resource. |
| `threads_per_vm` | 64 | threads | script error | `CreateThread` threads alive per resource. |
| `db_calls_per_turn` | 8 | calls | script error | Synchronous database calls in one server turn. |
| `client_kvp_keys` | 512 | keys | script error | Client key-value entries per resource. |
