//! Canonical scripting API binding table consumed by `tools/americasm-api-docgen` to emit
//! both Markdown documentation and LuaLS `---@meta` stubs (`cta_natives.lua`).

/// Parameter documentation for a single script binding.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ApiParamDoc {
    pub name: &'static str,
    pub lua_type: &'static str,
    pub description: &'static str,
}

/// Complete documentation record for a single built-in scripting global function.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ApiDocEntry {
    pub name: &'static str,
    pub category: &'static str,
    pub side: &'static str,
    pub summary: &'static str,
    pub params: &'static [ApiParamDoc],
    pub returns: &'static str,
    pub example: &'static str,
}

/// Authoritative table of all built-in resource-based Lua 5.4 host bindings.
pub const BUILTIN_API_DOCS: &[ApiDocEntry] = &[
    ApiDocEntry {
        name: "RegisterNetEvent",
        category: "Events",
        side: "shared",
        summary: "Marks an event name as network-callable and optionally attaches a handler function.",
        params: &[
            ApiParamDoc {
                name: "eventName",
                lua_type: "string",
                description: "Name of the network event.",
            },
            ApiParamDoc {
                name: "handler?",
                lua_type: "fun(...: any)",
                description: "Optional Lua callback invoked when the event fires.",
            },
        ],
        returns: "nil",
        example: "RegisterNetEvent('cta:hello', function(msg) print(msg) end)",
    },
    ApiDocEntry {
        name: "AddEventHandler",
        category: "Events",
        side: "shared",
        summary: "Registers a handler function for a local or registered network event.",
        params: &[
            ApiParamDoc {
                name: "eventName",
                lua_type: "string",
                description: "Name of the event to listen for.",
            },
            ApiParamDoc {
                name: "handler",
                lua_type: "fun(...: any)",
                description: "Callback receiving event arguments.",
            },
        ],
        returns: "nil",
        example: "AddEventHandler('onResourceStart', function(res) print(res) end)",
    },
    ApiDocEntry {
        name: "TriggerEvent",
        category: "Events",
        side: "shared",
        summary: "Triggers a local event across all loaded resources on the current side.",
        params: &[
            ApiParamDoc {
                name: "eventName",
                lua_type: "string",
                description: "Event identifier.",
            },
            ApiParamDoc {
                name: "...",
                lua_type: "any",
                description: "Bounded serializable arguments (<= 64 KiB).",
            },
        ],
        returns: "nil",
        example: "TriggerEvent('cta:localPing', 42)",
    },
    ApiDocEntry {
        name: "TriggerServerEvent",
        category: "Events",
        side: "client",
        summary: "Sends a bounded reliable NetEvent from the client to the server.",
        params: &[
            ApiParamDoc {
                name: "eventName",
                lua_type: "string",
                description: "Server event identifier.",
            },
            ApiParamDoc {
                name: "...",
                lua_type: "any",
                description: "Bounded serializable arguments (<= 64 KiB).",
            },
        ],
        returns: "nil",
        example: "TriggerServerEvent('cta:spawnCar', 'banshee')",
    },
    ApiDocEntry {
        name: "TriggerClientEvent",
        category: "Events",
        side: "server",
        summary: "Sends a bounded reliable NetEvent from the server to one player ID or -1 (broadcast).",
        params: &[
            ApiParamDoc {
                name: "eventName",
                lua_type: "string",
                description: "Client event identifier.",
            },
            ApiParamDoc {
                name: "target",
                lua_type: "integer",
                description: "Target PlayerId (> 0) or -1 to broadcast to all connected clients.",
            },
            ApiParamDoc {
                name: "...",
                lua_type: "any",
                description: "Bounded serializable arguments (<= 64 KiB).",
            },
        ],
        returns: "nil",
        example: "TriggerClientEvent('cta:notify', -1, 'Welcome to Harbor City!')",
    },
    ApiDocEntry {
        name: "RegisterCommand",
        category: "Commands",
        side: "shared",
        summary: "Registers a chat or console command with an optional restricted admin flag.",
        params: &[
            ApiParamDoc {
                name: "commandName",
                lua_type: "string",
                description: "Command name without leading slash.",
            },
            ApiParamDoc {
                name: "handler",
                lua_type: "fun(source: integer, args: string[], raw: string)",
                description: "Callback executed when the command is invoked.",
            },
            ApiParamDoc {
                name: "restricted?",
                lua_type: "boolean",
                description: "If true, requires Ed25519 admin privileges.",
            },
        ],
        returns: "nil",
        example: "RegisterCommand('pos', function(src, args) print(src) end, false)",
    },
    ApiDocEntry {
        name: "RegisterKeyMapping",
        category: "Commands",
        side: "client",
        summary: "Binds a user-remappable default key to a registered command.",
        params: &[
            ApiParamDoc {
                name: "commandString",
                lua_type: "string",
                description: "Command to invoke on key press.",
            },
            ApiParamDoc {
                name: "description",
                lua_type: "string",
                description: "Human-readable label shown in keybind settings.",
            },
            ApiParamDoc {
                name: "defaultMapper",
                lua_type: "string",
                description: "Input mapper device (e.g. 'keyboard', 'pad_digitalbutton').",
            },
            ApiParamDoc {
                name: "defaultParameter",
                lua_type: "string",
                description: "Default key name (e.g. 'F2', 'E').",
            },
        ],
        returns: "nil",
        example: "RegisterKeyMapping('+openmenu', 'Open Freeroam Menu', 'keyboard', 'F2')",
    },
    ApiDocEntry {
        name: "GetStateBag",
        category: "StateBags",
        side: "shared",
        summary: "Reads a State Bag key for 'global', 'player:<id>', or 'entity:<net_id>'.",
        params: &[
            ApiParamDoc {
                name: "bagName",
                lua_type: "string",
                description: "Target bag ('global', 'player:1', or 'entity:42').",
            },
            ApiParamDoc {
                name: "key",
                lua_type: "string",
                description: "State Bag key name.",
            },
        ],
        returns: "any",
        example: "local weather = GetStateBag('global', 'weather')",
    },
    ApiDocEntry {
        name: "SetStateBag",
        category: "StateBags",
        side: "shared",
        summary: "Sets a State Bag key (coalesced 1x/tick with equality deduplication).",
        params: &[
            ApiParamDoc {
                name: "bagName",
                lua_type: "string",
                description: "Target bag ('global', 'player:1', or 'entity:42').",
            },
            ApiParamDoc {
                name: "key",
                lua_type: "string",
                description: "State Bag key name.",
            },
            ApiParamDoc {
                name: "value",
                lua_type: "any",
                description: "Primitive value (nil, boolean, integer, number, string).",
            },
            ApiParamDoc {
                name: "replicated?",
                lua_type: "boolean",
                description: "Defaults to true; replicate to interested peers.",
            },
        ],
        returns: "nil",
        example: "SetStateBag('global', 'motd', 'Welcome!', true)",
    },
    ApiDocEntry {
        name: "GetPlayersCount",
        category: "Players",
        side: "shared",
        summary: "Returns the number of currently connected players in the session.",
        params: &[],
        returns: "integer",
        example: "local n = GetPlayersCount()",
    },
    ApiDocEntry {
        name: "GetPlayerIdentifier",
        category: "Players",
        side: "server",
        summary: "Returns the verified persistent Ed25519 `cta:<hex>` identity string for a connected player ID, or nil if unknown.",
        params: &[ApiParamDoc {
            name: "playerId",
            lua_type: "integer",
            description: "Connected player ID (`1..=65535`).",
        }],
        returns: "string?",
        example: "local ctaId = GetPlayerIdentifier(source)",
    },
    ApiDocEntry {
        name: "GetPlayerCoords",
        category: "Players",
        side: "shared",
        summary: "Returns a player's latest world position as (x, y, z), or the local player's coords when playerId is omitted on client.",
        params: &[ApiParamDoc {
            name: "playerId?",
            lua_type: "integer",
            description: "Optional PlayerId (defaults to the local player on client).",
        }],
        returns: "number?, number?, number?",
        example: "local x, y, z = GetPlayerCoords()",
    },
    ApiDocEntry {
        name: "GetPlayerHeading",
        category: "Players",
        side: "shared",
        summary: "Returns a player's heading in radians (or local player heading when omitted on client).",
        params: &[ApiParamDoc {
            name: "playerId?",
            lua_type: "integer",
            description: "Optional PlayerId (defaults to the local player on client).",
        }],
        returns: "number?",
        example: "local hdg = GetPlayerHeading()",
    },
    ApiDocEntry {
        name: "GetPlayerHealth",
        category: "Players",
        side: "shared",
        summary: "Returns a player's current health value (or local player health when omitted on client).",
        params: &[ApiParamDoc {
            name: "playerId?",
            lua_type: "integer",
            description: "Optional PlayerId (defaults to the local player on client).",
        }],
        returns: "number?",
        example: "local hp = GetPlayerHealth()",
    },
    ApiDocEntry {
        name: "IsPlayerInVehicle",
        category: "Players",
        side: "shared",
        summary: "Returns true if the specified player (or local player when omitted on client) is seated in a vehicle.",
        params: &[ApiParamDoc {
            name: "playerId?",
            lua_type: "integer",
            description: "Optional PlayerId (defaults to the local player on client).",
        }],
        returns: "boolean",
        example: "if IsPlayerInVehicle() then print('Driving') end",
    },
    ApiDocEntry {
        name: "GetShopZones",
        category: "World",
        side: "shared",
        summary: "Returns all server-registered RP Clothing and Barber shop zones.",
        params: &[],
        returns: "table[]",
        example: "for _, z in ipairs(GetShopZones()) do print(z.id, z.kind) end",
    },
    ApiDocEntry {
        name: "GetCurrentShopZone",
        category: "World",
        side: "client",
        summary: "Returns the RP ShopZone table the local player is currently standing inside, or nil.",
        params: &[],
        returns: "table?",
        example: "local zone = GetCurrentShopZone(); if zone then ShowHelpText('[E] ' .. zone.name) end",
    },
    ApiDocEntry {
        name: "AddBlipForCoord",
        category: "World",
        side: "client",
        summary: "Creates a resource-owned coordinate map blip (allowlisted in story blip sweep, max 64 per resource) and returns its numeric handle.",
        params: &[
            ApiParamDoc {
                name: "x",
                lua_type: "number",
                description: "World X coordinate.",
            },
            ApiParamDoc {
                name: "y",
                lua_type: "number",
                description: "World Y coordinate.",
            },
            ApiParamDoc {
                name: "z",
                lua_type: "number",
                description: "World Z coordinate.",
            },
            ApiParamDoc {
                name: "label",
                lua_type: "string",
                description: "Short display label for the blip (<= 64 bytes).",
            },
        ],
        returns: "integer",
        example: "local blip = AddBlipForCoord(298.5, -584.2, 43.3, 'Hospital')",
    },
    ApiDocEntry {
        name: "RemoveBlip",
        category: "World",
        side: "client",
        summary: "Removes a coordinate blip previously created by this resource via AddBlipForCoord.",
        params: &[ApiParamDoc {
            name: "blipId",
            lua_type: "integer",
            description: "Numeric blip handle returned by AddBlipForCoord.",
        }],
        returns: "boolean",
        example: "RemoveBlip(blip)",
    },
    ApiDocEntry {
        name: "ShowNotification",
        category: "HUD",
        side: "client",
        summary: "Displays a transparent toast notification above the minimap (bounded to 256 UTF-8 bytes with auto-fade TTL).",
        params: &[ApiParamDoc {
            name: "text",
            lua_type: "string",
            description: "Notification text to display.",
        }],
        returns: "nil",
        example: "ShowNotification('Welcome to Harbor City!')",
    },
    ApiDocEntry {
        name: "ShowHelpText",
        category: "HUD",
        side: "client",
        summary: "Displays a compact contextual help prompt on the HUD (bounded to 256 UTF-8 bytes).",
        params: &[ApiParamDoc {
            name: "text",
            lua_type: "string",
            description: "Help prompt text (e.g. '[E] Open Shop').",
        }],
        returns: "nil",
        example: "ShowHelpText('[E] Open Downtown Clothing Boutique')",
    },
    ApiDocEntry {
        name: "OnTick",
        category: "Scheduling",
        side: "shared",
        summary: "Registers a per-tick callback guarded by the Lua 5.4 CPU watchdog (0.5 ms warn / 2 ms abort).",
        params: &[ApiParamDoc {
            name: "handler",
            lua_type: "fun(dtMs: integer)",
            description: "Tick callback receiving elapsed milliseconds.",
        }],
        returns: "nil",
        example: "OnTick(function(dt) end)",
    },
    ApiDocEntry {
        name: "CreateThread",
        category: "Scheduling",
        side: "shared",
        summary: "Spawns a cooperative Lua 5.4 coroutine thread (also aliased as Citizen.CreateThread) guarded by the CPU watchdog and per-VM active thread cap (64).",
        params: &[ApiParamDoc {
            name: "fn",
            lua_type: "fun()",
            description: "Coroutine body function executed cooperatively across server/client ticks.",
        }],
        returns: "nil",
        example: "CreateThread(function() while true do Wait(1000) print('heartbeat') end end)",
    },
    ApiDocEntry {
        name: "Wait",
        category: "Scheduling",
        side: "shared",
        summary: "Yields the active CreateThread/SetTimeout coroutine for at least ms milliseconds (also aliased as Citizen.Wait; Wait(0) yields until the next tick).",
        params: &[ApiParamDoc {
            name: "ms",
            lua_type: "integer",
            description: "Minimum delay in milliseconds (0 yields to the next tick).",
        }],
        returns: "nil",
        example: "Wait(500)",
    },
    ApiDocEntry {
        name: "SetTimeout",
        category: "Scheduling",
        side: "shared",
        summary: "Schedules a one-shot callback to run after delayMs milliseconds inside a watchdog-guarded coroutine.",
        params: &[
            ApiParamDoc {
                name: "delayMs",
                lua_type: "integer",
                description: "Delay in milliseconds before invoking fn.",
            },
            ApiParamDoc {
                name: "fn",
                lua_type: "fun()",
                description: "Callback function invoked once the timer elapses.",
            },
        ],
        returns: "nil",
        example: "SetTimeout(2000, function() print('2s elapsed') end)",
    },
    ApiDocEntry {
        name: "GetConvar",
        category: "ConVars",
        side: "shared",
        summary: "Reads a string ConVar value by name, returning defaultValue if unset.",
        params: &[
            ApiParamDoc {
                name: "name",
                lua_type: "string",
                description: "ConVar key (1..=64 ASCII [A-Za-z0-9_.:-]).",
            },
            ApiParamDoc {
                name: "defaultValue",
                lua_type: "string",
                description: "Fallback string returned when the ConVar is not set.",
            },
        ],
        returns: "string",
        example: "local motd = GetConvar('sv_motd', 'Welcome!')",
    },
    ApiDocEntry {
        name: "GetConvarInt",
        category: "ConVars",
        side: "shared",
        summary: "Reads an integer ConVar value by name, returning defaultValue if unset or non-numeric.",
        params: &[
            ApiParamDoc {
                name: "name",
                lua_type: "string",
                description: "ConVar key (1..=64 ASCII [A-Za-z0-9_.:-]).",
            },
            ApiParamDoc {
                name: "defaultValue",
                lua_type: "integer",
                description: "Fallback integer returned when the ConVar is unset or unparseable.",
            },
        ],
        returns: "integer",
        example: "local maxPlayers = GetConvarInt('sv_maxclients', 64)",
    },
    ApiDocEntry {
        name: "SetConvar",
        category: "ConVars",
        side: "server",
        summary: "Sets a server-only ConVar (max 64 B key, 512 B value, 256 ConVars total). Returns nil on client VMs.",
        params: &[
            ApiParamDoc {
                name: "name",
                lua_type: "string",
                description: "ConVar key (1..=64 ASCII [A-Za-z0-9_.:-]).",
            },
            ApiParamDoc {
                name: "value",
                lua_type: "string",
                description: "ConVar string value (<= 512 bytes).",
            },
        ],
        returns: "boolean",
        example: "SetConvar('sv_economy_tax', '5')",
    },
    ApiDocEntry {
        name: "SetConvarReplicated",
        category: "ConVars",
        side: "server",
        summary: "Sets a server-authoritative ConVar marked for replication to clients (max 64 B key, 512 B value). Returns nil on client VMs.",
        params: &[
            ApiParamDoc {
                name: "name",
                lua_type: "string",
                description: "ConVar key (1..=64 ASCII [A-Za-z0-9_.:-]).",
            },
            ApiParamDoc {
                name: "value",
                lua_type: "string",
                description: "Replicated string value (<= 512 bytes).",
            },
        ],
        returns: "boolean",
        example: "SetConvarReplicated('sv_rp_mode', 'strict')",
    },
    ApiDocEntry {
        name: "SetPlayerRoutingBucket",
        category: "RoutingBuckets",
        side: "server",
        summary: "Assigns a player to an instanced routing bucket (dimension ID; default 0). Players only sync snapshots, vehicles, proximity voice, and entity ownership with peers in the same bucket.",
        params: &[
            ApiParamDoc {
                name: "playerId",
                lua_type: "integer",
                description: "Target PlayerId.",
            },
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Routing bucket / dimension ID (0 = default shared world).",
            },
        ],
        returns: "nil",
        example: "SetPlayerRoutingBucket(source, 42)",
    },
    ApiDocEntry {
        name: "GetPlayerRoutingBucket",
        category: "RoutingBuckets",
        side: "server",
        summary: "Returns the current routing bucket (dimension ID) assigned to a player (0 by default).",
        params: &[ApiParamDoc {
            name: "playerId",
            lua_type: "integer",
            description: "Target PlayerId.",
        }],
        returns: "integer",
        example: "local dim = GetPlayerRoutingBucket(source)",
    },
    ApiDocEntry {
        name: "SetEntityRoutingBucket",
        category: "RoutingBuckets",
        side: "server",
        summary: "Moves a networked vehicle/entity (`NetEntityId`) into a specific routing bucket (dimension ID).",
        params: &[
            ApiParamDoc {
                name: "netId",
                lua_type: "integer",
                description: "Network entity ID (`NetEntityId`).",
            },
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Routing bucket / dimension ID (0 = default shared world).",
            },
        ],
        returns: "nil",
        example: "SetEntityRoutingBucket(vehNetId, 42)",
    },
    ApiDocEntry {
        name: "DbQuery",
        category: "Database",
        side: "server",
        summary: "Executes a read-only parameterized SQL SELECT confined to this resource's `res_<name>__*` table namespace (positional `?` params, max 256 rows).",
        params: &[
            ApiParamDoc {
                name: "sql",
                lua_type: "string",
                description: "Parameterized SELECT statement targeting `res_<resource>__*` tables.",
            },
            ApiParamDoc {
                name: "params?",
                lua_type: "any[]",
                description: "Optional 1-indexed array of positional `?` parameter values.",
            },
        ],
        returns: "table[]",
        example: "local rows = DbQuery('SELECT id, stock FROM res_shop__items WHERE id = ?', { 1 })",
    },
    ApiDocEntry {
        name: "DbExecute",
        category: "Database",
        side: "server",
        summary: "Executes a parameterized SQL write (`CREATE TABLE`/`INSERT`/`UPDATE`/`DELETE`/`DROP TABLE`) confined to this resource's `res_<name>__*` namespace.",
        params: &[
            ApiParamDoc {
                name: "sql",
                lua_type: "string",
                description: "Parameterized DDL/DML statement targeting `res_<resource>__*` tables.",
            },
            ApiParamDoc {
                name: "params?",
                lua_type: "any[]",
                description: "Optional 1-indexed array of positional `?` parameter values.",
            },
        ],
        returns: "integer",
        example: "local changed = DbExecute('INSERT INTO res_shop__items (name, price) VALUES (?, ?)', { 'Jacket', 250 })",
    },
    ApiDocEntry {
        name: "CancelEvent",
        category: "Events",
        side: "shared",
        summary: "Cancels the currently dispatching cancellable hook (such as OnEntityCreating or OnWeaponDamage).",
        params: &[],
        returns: "nil",
        example: "AddEventHandler('OnEntityCreating', function(src, kind, model) CancelEvent() end)",
    },
    ApiDocEntry {
        name: "WasEventCanceled",
        category: "Events",
        side: "shared",
        summary: "Returns true if CancelEvent() was invoked during the current event dispatch.",
        params: &[],
        returns: "boolean",
        example: "if WasEventCanceled() then return end",
    },
    ApiDocEntry {
        name: "PerformHttpRequest",
        category: "Webhooks",
        side: "server",
        summary: "Enqueues an off-tick SSRF-safe HTTP/HTTPS webhook request to an allowlisted host (max 16 KiB body, private/loopback/metadata IPs blocked post-DNS).",
        params: &[
            ApiParamDoc {
                name: "url",
                lua_type: "string",
                description: "Target http:// or https:// URL whose host is in webhook_allowed_hosts.",
            },
            ApiParamDoc {
                name: "method?",
                lua_type: "string",
                description: "HTTP method (default 'POST').",
            },
            ApiParamDoc {
                name: "body?",
                lua_type: "string",
                description: "Optional request payload (max 16 KiB).",
            },
            ApiParamDoc {
                name: "headers?",
                lua_type: "table<string, string>",
                description: "Optional flat header map.",
            },
        ],
        returns: "boolean, string",
        example: "local ok, status = PerformHttpRequest('https://hooks.example.com/audit', 'POST', '{\"event\":\"join\"}')",
    },
    ApiDocEntry {
        name: "GetPlayerMoney",
        category: "Economy",
        side: "server",
        summary: "Reads a player's server-authoritative balance for `'cash'`, `'bank'`, or a custom `^[a-z0-9_]{1,24}$` account persisted in SQLite WAL.",
        params: &[
            ApiParamDoc {
                name: "src",
                lua_type: "integer",
                description: "Connected player ID (`1..=65535`).",
            },
            ApiParamDoc {
                name: "account",
                lua_type: "string",
                description: "Account name (`'cash'`, `'bank'`, or custom `^[a-z0-9_]{1,24}$`).",
            },
        ],
        returns: "integer | nil, string?",
        example: "local cash = GetPlayerMoney(source, 'cash')",
    },
    ApiDocEntry {
        name: "SetPlayerMoney",
        category: "Economy",
        side: "server",
        summary: "Sets a player's balance for `'cash'`, `'bank'`, or a custom account to a non-negative integer and persists off-tick in SQLite WAL.",
        params: &[
            ApiParamDoc {
                name: "src",
                lua_type: "integer",
                description: "Connected player ID (`1..=65535`).",
            },
            ApiParamDoc {
                name: "account",
                lua_type: "string",
                description: "Account name (`'cash'`, `'bank'`, or custom `^[a-z0-9_]{1,24}$`).",
            },
            ApiParamDoc {
                name: "amount",
                lua_type: "integer",
                description: "New non-negative integer balance (`0..=1000000000`).",
            },
        ],
        returns: "boolean, integer | string",
        example: "local ok, bal = SetPlayerMoney(source, 'bank', 10000)",
    },
    ApiDocEntry {
        name: "AddPlayerMoney",
        category: "Economy",
        side: "server",
        summary: "Credits a non-negative integer amount to a player's account with overflow checks and off-tick SQLite WAL persistence.",
        params: &[
            ApiParamDoc {
                name: "src",
                lua_type: "integer",
                description: "Connected player ID (`1..=65535`).",
            },
            ApiParamDoc {
                name: "account",
                lua_type: "string",
                description: "Account name (`'cash'`, `'bank'`, or custom `^[a-z0-9_]{1,24}$`).",
            },
            ApiParamDoc {
                name: "delta",
                lua_type: "integer",
                description: "Non-negative integer amount to add.",
            },
        ],
        returns: "boolean, integer | string",
        example: "local ok, bal = AddPlayerMoney(source, 'cash', 500)",
    },
    ApiDocEntry {
        name: "RemovePlayerMoney",
        category: "Economy",
        side: "server",
        summary: "Debits a non-negative integer amount from a player's account (rejecting overdrafts) and persists off-tick in SQLite WAL.",
        params: &[
            ApiParamDoc {
                name: "src",
                lua_type: "integer",
                description: "Connected player ID (`1..=65535`).",
            },
            ApiParamDoc {
                name: "account",
                lua_type: "string",
                description: "Account name (`'cash'`, `'bank'`, or custom `^[a-z0-9_]{1,24}$`).",
            },
            ApiParamDoc {
                name: "delta",
                lua_type: "integer",
                description: "Non-negative integer amount to deduct.",
            },
        ],
        returns: "boolean, integer | string",
        example: "local ok, bal = RemovePlayerMoney(source, 'cash', 200)",
    },
    ApiDocEntry {
        name: "TransferPlayerMoney",
        category: "Economy",
        side: "server",
        summary: "Atomically transfers a positive integer amount between two connected players on the same account and persists both accounts off-tick in SQLite WAL.",
        params: &[
            ApiParamDoc {
                name: "from",
                lua_type: "integer",
                description: "Sender player ID (`1..=65535`).",
            },
            ApiParamDoc {
                name: "to",
                lua_type: "integer",
                description: "Recipient player ID (`1..=65535`, distinct from `from`).",
            },
            ApiParamDoc {
                name: "account",
                lua_type: "string",
                description: "Account name (`'cash'`, `'bank'`, or custom `^[a-z0-9_]{1,24}$`).",
            },
            ApiParamDoc {
                name: "amount",
                lua_type: "integer",
                description: "Positive integer amount to transfer.",
            },
        ],
        returns: "boolean, integer | string, integer?",
        example: "local ok, fromBal, toBal = TransferPlayerMoney(src, target, 'bank', 1500)",
    },
];
