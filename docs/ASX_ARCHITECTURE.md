# ASX architecture and module contracts

ASX (AmericasM Scripting eXtended) is the roleplay framework that ships with AmericasM 4.0. It is a
set of ordinary resources (`resources/asx-*`) built only on the platform's public APIs:
`americasm-mysql`, `americasm-lib` and the exports of the bundled `americasm-*` resources. This
document is the contract between those resources. Anything not written here is internal and may
change.

## 1. Platform facts

These are the platform behaviours ASX is designed around. They were checked against the source of
`americasm-mysql`, the MySQL translator in `americasm-scripting` and the Lua runtime.

| Area | What the platform does | What ASX does |
|---|---|---|
| Database | `americasm-mysql` translates MySQL-dialect statements to SQLite and stores every table as `res_mysql__<name>`, shared by all resources that use the MySQL API. | All ASX tables are prefixed `asx_` and are owned by `asx-core` migrations. Other resources read them through `asx-core` exports, not directly. |
| Statement limits | One statement per call, at most 32 parameters. Statement length is capped (2048 characters on 2.x, 16 KiB on 3.0). A query returns at most 256 rows, and a single cell holds at most 16 KiB. | Every schema statement stays under 2048 characters so the schema runs on both. Lists that can grow (ledger, invoices) are always read with `LIMIT` and paged. JSON columns (metadata, skin, mods) are size-checked in Lua before writing. |
| DDL | 2.x: `CREATE/DROP TABLE` and `ALTER TABLE ADD COLUMN` only. 3.0 adds `CREATE [UNIQUE] INDEX`, `DROP INDEX` and `ALTER TABLE MODIFY/CHANGE/DROP/RENAME`. | Migrations use only `CREATE TABLE IF NOT EXISTS`, so the same schema runs on 2.x and 3.0. |
| Keys | In `CREATE TABLE`, plain `KEY`/`INDEX` entries are dropped; `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY` and `CHECK` are kept. Foreign keys are enforced. | Lookup indexes are `UNIQUE` composites that end in the primary key (`UNIQUE (citizenid, plate)`), which indexes the leading column without changing uniqueness. `CHECK` constraints guard balances, counts and states. |
| Comments | SQL comments inside statements are not something to rely on. | Schema statements carry no comments; the Lua around them does. |
| Transactions | `MySQL.transaction.await` runs every statement or none (`MySqlTransaction`). A failing `CHECK` aborts the whole transaction. | Every money and item change is one transaction that writes the balance, the ledger row and the audit row together. |
| DB budget | A script turn may make at most 8 database calls; `MySQL.*.await` waits a tick and retries when the budget is used up, but only inside `CreateThread`. The budget resets when a command, callback, event, tick or host export enters the VM, but not when another resource calls one of its exports. So every resource calling `asx-core` exports in one tick shares `asx-core`'s 8 calls. | Work that may need more than 8 calls (migrations, flushes, self-tests) runs in `CreateThread`. Each export stays at 1 to 3 calls (create 2, load 1, money 1). When the budget runs out the export returns `false, "busy"` and has written nothing; callers retry next tick (the selection screen does this itself). |
| Exports | An export returns one value; extra return values are dropped across resources. | Mutating exports return `{ ok, value, error }`. `ASX.core(name, ...)` in `imports.lua` unpacks it back into `ok, value` or `false, error`. |
| Lua sandbox | Pattern quantifiers are capped (at most 4 per pattern), and that error cannot be caught with `pcall`. There is no `json` global. `TriggerClientEvent` exists on both sides. | Patterns stay small and are tested. `asx-core/shared/json.lua` is the codec. The server side is detected with `type(RegisterServerCallback) == "function"`. |
| Cross-resource calls | Exports carry plain values. Functions, metatables and objects do not cross resource VMs. | `xPlayer` is not an export. `@asx-core/imports.lua` rebuilds `ASX` and `xPlayer` proxies inside each consuming resource on top of plain exports. |
| `americasm-lib` | Imported per VM through `@americasm-lib/init.lua`. 3.0 has `lib.callback`, `lib.points`, `lib.zones`, `lib.target`, `lib.isAllowed`, `lib.throttle`. Older builds may lack some of them. | `asx-core/shared/lib_compat.lua` fills only what is missing, and steps aside when the real one exists. |
| Identity | `GetPlayerIdentifier(src)` returns the verified persistent `cta:<hex>` identity. | `asx_users.identifier` is that string. Characters hang off it. |
| Headless tests | `americasm-cli test <resource>` boots a server and client VM on an in-memory database, runs `tests/*.test.lua`, and fails on a tick over budget (2 ms server, 0.48 ms client), a quarantined resource or a leaked handle. | Each ASX resource ships `tests/` that run there before anything is tried in game. |
| Economy | The platform has its own `americasm-economy`. | ASX money lives only in `asx_characters`. It is never mirrored into the native economy or `americasm-economy`. |

## 2. Resources

| Resource | Owns | Depends on |
|---|---|---|
| `asx-core` | Schema and migrations, users, characters, accounts, jobs and grades, groups, metadata, callbacks, commands, usable-item routing, persistence, audit. | `americasm-mysql`, `americasm-lib` |
| `asx-compat-esx` | The `es_extended` / `getSharedObject` API surface mapped onto `asx-core`, for community scripts written against it. | `asx-core` |
| `asx-multichar` | Character selection: slot cards, create and delete with typed confirmation, switching characters. | `asx-core` |
| `asx-identity` | New-character registration (name, date of birth, sex, height) and the spawn selector for a character's first spawn. | `asx-core`, `americasm-spawnmanager` |
| `asx-inventory` | Slot and weight containers: pockets, hotbar, stashes, trunks, gloveboxes, drops; weapon items. | `asx-core` |
| `asx-shops` | Shops and job armories driven by config. | `asx-core`, `asx-inventory` |
| `asx-banking` | Bank and ATM interface, transfers, paged history, society accounts for bosses. | `asx-core` |
| `asx-billing` | Invoices between characters and societies. | `asx-core` |
| `asx-society` | Society vaults, employee roster, grade salaries, payroll. | `asx-core` |
| `asx-vehicles` | Owned vehicles, keys, fuel. | `asx-core` |
| `asx-garages` | Public and job garages, impound. | `asx-core`, `asx-vehicles` |
| `asx-housing` | Properties, instanced interiors, wardrobe, stash, keys. | `asx-core`, `asx-inventory` |
| `asx-police`, `asx-ems`, `asx-mechanic`, `asx-civilian-jobs` | The starter jobs. | `asx-core` and the modules they use |

## 3. Schema

Fifteen tables, created by four ordered migrations in `asx-core/server/schema.lua` and recorded in
`asx_migrations`. A shipped migration is never edited; changes are new migrations.

| Table | Key | Purpose |
|---|---|---|
| `asx_users` | `identifier` | One row per platform identity: display name, optional per-user slot limit, first and last seen. |
| `asx_characters` | `citizenid`; `UNIQUE (identifier, slot)`, `UNIQUE (phone)` | A character: identity fields, the three money accounts, job, grade and duty, metadata, last position, skin, playtime. |
| `asx_jobs` | `name` | Jobs, seeded from config. |
| `asx_job_grades` | `(job_name, grade)` | Grades with label, salary and boss flag. |
| `asx_audit` | `id` | Append-only log of every money, job, group and admin action. |
| `asx_society_accounts` | `society` | Society treasuries. |
| `asx_bank_transactions` | `id`; `UNIQUE (account_id, id)` | Ledger for personal and society accounts, with the balance after each entry. |
| `asx_invoices` | `id`; `UNIQUE (recipient, id)` | Invoices and their state. |
| `asx_stashes` | `inv_id`; `UNIQUE (owner, inv_id)` | Every container and its limits. |
| `asx_inventory` | `(inv_id, slot)` | Item stacks per container slot. |
| `asx_vehicles` | `plate`; `UNIQUE (citizenid, plate)` | Owned vehicles, health, fuel, garage state. |
| `asx_vehicle_keys` | `(plate, citizenid)` | Shared vehicle keys. |
| `asx_properties` | `id`; `UNIQUE (owner, id)` | Properties and their owner. |
| `asx_property_keys` | `(property_id, citizenid)` | Shared property keys. |
| `asx_migrations` | `version` | Applied migrations. |

Deleting a character cascades to its pockets and owned stashes, their items, its vehicles and their
keys, keys it holds, and invoices it received. Properties it owned and invoices it sent are kept and
released (`ON DELETE SET NULL`).

Container ids: `player:<citizenid>`, `stash:<name>`, `trunk:<plate>`, `glovebox:<plate>`,
`society:<job>`, `property:<id>`, `drop:<n>`.

`asx-core` runs a schema self-test (`asx_schematest` in the server console, or the `SchemaSelfTest`
export). On a scratch user it proves that an overdraft rolls back the whole transaction including an
earlier credit, two characters cannot share a slot, an empty stack and an item in a missing container
are refused, vehicle state and health stay in range, a valid vehicle and invoice are accepted, and
deleting the character leaves nothing behind.

## 4. asx-core contract

### Server exports

All take and return plain values. Rows marked "result" return `{ ok = true, value = v }` or
`{ ok = false, error = reason }` (see section 1); `ASX.core` turns that into `ok, v` or `false, reason`.
A reason of `"busy"` means retry next tick.

| Export | Returns |
|---|---|
| `GetPlayerData(src)` | The loaded character as a table, or nil. |
| `GetPlayerByIdentifier(identifier)`, `GetPlayerByCitizenId(citizenid)` | Player data of an online character, or nil. |
| `GetPlayers(key?, value?)` | List of `{ source, citizenid, job, ... }`, optionally filtered (`"job", "police"`). |
| `AddMoney(src, account, amount, reason)`, `RemoveMoney(...)`, `SetMoney(...)` | Result: new balance. |
| `TransferMoney(fromSrc, toCitizenId, account, amount, reason)` | Result: new balance. The recipient may be offline. |
| `SetJob(src, job, grade)`, `SetDuty(src, onDuty)` | Result. |
| `GetMetadata(src, key)`, `SetMetadata(src, key, value)` | Value; result. |
| `HasGroup(src, group)`, `IsAllowed(src, perm)` | Boolean. |
| `RegisterUsableItem(item)` | Marks an item usable by the calling resource; uses arrive as `asx:internal:useItem`. |
| `GetJobs()` | Jobs with grades. |
| `ListCharacters(src)` | `{ maxSlots, characters }`, or nil when busy. |
| `CreateCharacter(src, data)`, `DeleteCharacter(src, citizenid)` | Result: citizen id; result. |
| `LoadCharacter(src, citizenid, spawn?)`, `UnloadCharacter(src, reason)` | Result. |
| `SetSkin(src, skin)`, `UseItem(src, item, ...)` | Result. |
| `SchemaState()`, `SchemaSelfTest()`, `SchemaSelfTestResult()` | See section 3. |

Money rules:

- Accounts are `cash`, `bank` and `black_money`.
- An amount is a finite integer from 1 to 1,000,000,000 per call. Balances stay within 0 to 10^12;
  the database `CHECK` constraints enforce the same bounds.
- One transaction writes the new balance, the bank ledger row (bank only) and the audit row. Memory
  is updated only after the commit succeeds, so a failed write never shows a balance that is not
  stored.

Mutating exports accept calls only from `asx-*` resources and from resources listed in
`ASXConfig.trustedResources`, checked with `GetInvokingResource()`. Read-only exports are open.

### Events

| Event | Side | Payload |
|---|---|---|
| `asx:playerLoaded` | server and client | `src, playerData` once a character is selected. |
| `asx:playerLogout` | server and client | `src, citizenid` when the character is unloaded (drop, logout, switch). |
| `asx:setAccountMoney` | client | `{ account, money }` after a committed change. |
| `asx:setJob` | client | The new job table. |
| `asx:client:playerData` | client | Full player data refresh. |
| `asx:internal:useItem` | server | `src, item, slotData` to the resource that registered the item. |

Clients send intents only. Every request is validated on the server against the loaded character,
rate limited per player and refused when the character is busy.

### imports.lua

`@asx-core/imports.lua` gives each consuming resource:

- `ASX.GetPlayerFromId(src)`, `ASX.GetPlayerFromIdentifier(id)`, `ASX.GetExtendedPlayers(key?, val?)`
  returning `xPlayer` proxies whose methods call the exports above.
- `ASX.RegisterServerCallback(name, cb)` / `ASX.TriggerServerCallback(name, cb, ...)` on top of
  `lib.callback`, with a per-player rate limit.
- `ASX.RegisterCommand(name, group, cb, allowConsole, suggestion)` with typed arguments
  (`number`, `string`, `player`, `account`) and a group check.
- `ASX.RegisterUsableItem(item, cb)`.

### Lifecycle

- Load: selecting a character reads one row and builds the player in memory.
- Money, job, group and items write through immediately. Position, metadata and playtime are marked
  dirty and flushed on an interval, on drop, on logout, on character switch and on resource stop.
- Logout and switch flush first, then clear everything held for that player, so nothing carries over
  to the next character.
- Each character and each container has a lock. An operation that finds the lock taken is refused,
  not queued, so a double click cannot run twice. Operations that touch two containers lock them in a
  fixed order (sorted by id) so two transfers in opposite directions cannot deadlock.

## 5. Integration with platform resources

ASX uses only their public exports.

| Resource | Used for |
|---|---|
| `americasm-permissions` | Group mapping: `owner` becomes `superadmin`; `admin` and `mod` keep their names; everything else is `user`. Permission checks go through `lib.isAllowed`. |
| `americasm-spawnmanager` | `getSpawnPoints` for the first-spawn selector and `requestRespawn` as a fallback. Returning characters are placed with `SetPlayerCoords` at their saved position. |
| `americasm-character-creator` | The look of the first character, when the creator is enabled and the identity is not locked yet. |
| `americasm-death-respawn` | `IsDowned`, so a downed player cannot log out or switch character to escape. |

Routing buckets: the platform creator uses `10000 + src`, ASX character selection uses
`20000 + src`, property interiors use `30000 + n`.

## 6. Open questions and decisions

- Appearance: the platform stores one appearance per identity. ASX keeps a skin per character in
  `asx_characters.skin` and applies it with `SetPlayerAppearance` when the character is selected,
  only when the character saved one: without it the platform's stored look stays.
  Whether the platform should store appearance per character instead is open.
- Base branch: ASX is developed on the 3.0 integration branch and must keep running on 2.x, which is
  why the schema uses only the shared subset of the MySQL translator.
- Decided: ASX money is ASX-only. It is not mirrored into the native economy or `americasm-economy`.
  An ASX HUD showing the balances comes later.

## 7. Lessons from building the resources

These cost time once. Each has a test that would fail if it came back.

| What happens | What to do |
|---|---|
| `exports["res"][name](exports["res"], ...)` passes a new proxy as the first argument, because every lookup builds a new proxy. | Call `exports["res"][name](...)` or `exports["res"]:Name(...)`. |
| `asx_stashes.owner` is a foreign key to `asx_characters`. A company or home id there fails the insert. | Register company and home containers with no owner; access is checked by the resource that opens them. |
| An `UPDATE` that matches no rows does not fail a transaction. | Lock the record in Lua (`paying[id]`, `releasing[plate]`, `working[id]`), re-read its state, then pay with the update as one step. |
| `nil` in a parameter list shortens it and shifts the rest. | Pass `''` and write `NULLIF(?, '')` in SQL, or write `NULL` literally. |
| `Wait` only works inside a thread, and an export call does not reset the 8-call DB budget. | Exports that may run long start `CreateThread` and use `Wait(0)` between batches. Seeds run in a thread from `ASXOnSchemaReady`. |
| `GetSpawnedVehicleState` is filled by the server tick, so it is `nil` in `americasm-cli test`. | Keep the spawn position and fall back to it. |
| In `americasm-cli test`, new players stand at (0, 0, 0), only the first player follows `Test.setLocalPlayerPos`, and server positions refresh when a player connects. | Move the local player, then connect a spare player before checking distances. |
| `lib.throttle` refills by CPU clock, so a fast test runs out. | Spin briefly (`pause(0.3)`) between calls in tests. |
| `--profile` re-reads a resource's last callback time when it runs no Lua, so a resource with no loops shows its last test call as "idle" (avg = max). | Judge idle cost by resources that vary, or read the code for loops. |

## 8. In-game check

`resources/asx-livecheck` is development only and never in the starter template. With the
`asx_livecheck = "1"` convar it takes the first player through character creation, shop, bank,
bills, boss menu, dealer, garage, locks, apartment storage and a delivery over the real network
path, and prints `PASS`/`FAIL` lines and a `DONE passed=N failed=M` summary to the server console.
Each ASX screen listens for the local client event `asx:dev:screen` so the check can open it for a
capture without key presses.
