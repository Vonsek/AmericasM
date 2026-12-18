//! What server scripts on Node.js get (`allow_node_resources`): which documented functions are
//! globals there too, and Node's own globals, which work differently from Lua.

/// Lua globals a Node resource does not get, because Node has its own way (`Wait` returns a
/// promise; timers are Node's). Keep in step with `api_names` in `americasm-script-node`.
pub const NOT_ON_NODE: &[&str] = &["CreateThread", "Wait", "SetTimeout", "Citizen"];

/// Where a documented function can be called: `lua`, and `node` when a Node resource gets the
/// same function as a global (every server or shared function whose name starts with a capital
/// letter, except [`NOT_ON_NODE`]).
pub fn runtimes(name: &str, side: &str) -> &'static [&'static str] {
    let on_node = side != "client"
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && !NOT_ON_NODE.contains(&name);
    if on_node { &["lua", "node"] } else { &["lua"] }
}

/// One of Node's own globals.
pub struct NodeGlobal {
    pub name: &'static str,
    /// `function` or `value`.
    pub kind: &'static str,
    /// Other names for the same global.
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    /// Name, type, optional, description.
    pub params: &'static [(&'static str, &'static str, bool, &'static str)],
    /// For a value, its type.
    pub returns: &'static str,
    pub example: &'static str,
}

const HANDLER: (&str, &str, bool, &str) = (
    "handler",
    "fun(...: any)",
    false,
    "Gets the event's arguments; may be async.",
);
const EVENT: (&str, &str, bool, &str) = ("eventName", "string", false, "Event name.");
const ARGS: (&str, &str, bool, &str) = ("...", "any", true, "Arguments for the handlers.");

/// Node's own globals, as `bootstrap.js` in `americasm-script-node` defines them.
pub const NODE_GLOBALS: &[NodeGlobal] = &[
    NodeGlobal {
        name: "on",
        kind: "function",
        aliases: &["AddEventHandler"],
        summary: "Adds a handler for a local, built-in or registered network event, as AddEventHandler does in Lua.",
        params: &[EVENT, HANDLER],
        returns: "nil",
        example: "on('playerDropped', (reason) => console.log(`left: ${reason}`));",
    },
    NodeGlobal {
        name: "onNet",
        kind: "function",
        aliases: &[],
        summary: "Marks an event as network-callable (RegisterNetEvent) and adds a handler for it. In the handler, the global `source` is the player who sent it.",
        params: &[EVENT, HANDLER],
        returns: "nil",
        example: "onNet('shop:buy', (item) => console.log(GetPlayerName(source), item));",
    },
    NodeGlobal {
        name: "emit",
        kind: "function",
        aliases: &["TriggerEvent"],
        summary: "Triggers a local event in every resource on the server, Lua and Node.",
        params: &[EVENT, ARGS],
        returns: "nil",
        example: "emit('shop:restock', 'bread', 10);",
    },
    NodeGlobal {
        name: "emitNet",
        kind: "function",
        aliases: &["TriggerClientEvent"],
        summary: "Sends an event to one player, or to everyone with -1, as TriggerClientEvent does in Lua.",
        params: &[
            EVENT,
            ("target", "integer", false, "Player id, or -1 for everyone."),
            ARGS,
        ],
        returns: "nil",
        example: "emitNet('shop:bought', source, 'bread');",
    },
    NodeGlobal {
        name: "setTick",
        kind: "function",
        aliases: &[],
        summary: "Runs a function about every 16 ms until clearTick. An async function's next run waits until the previous one has finished.",
        params: &[(
            "handler",
            "fun(): any",
            false,
            "Runs each time; may be async.",
        )],
        returns: "integer",
        example: "const tick = setTick(async () => { await Wait(1000); });",
    },
    NodeGlobal {
        name: "clearTick",
        kind: "function",
        aliases: &[],
        summary: "Stops a function started with setTick.",
        params: &[("tick", "integer", false, "The id setTick returned.")],
        returns: "nil",
        example: "clearTick(tick);",
    },
    NodeGlobal {
        name: "Wait",
        kind: "function",
        aliases: &["Delay"],
        summary: "Returns a promise that resolves after at least `ms` milliseconds; `await` it. Unlike Lua's Wait it pauses nothing else. Node resources have no CreateThread or SetTimeout: use async functions, setTick and Node's own timers.",
        params: &[("ms", "integer", true, "Milliseconds; defaults to 0.")],
        returns: "promise",
        example: "await Wait(1000);",
    },
    NodeGlobal {
        name: "source",
        kind: "value",
        aliases: &[],
        summary: "While an event handler or command runs, the player who sent the network event or ran the command; null otherwise. Read it before the first `await`.",
        params: &[],
        returns: "integer?",
        example: "onNet('hello', () => emitNet('hi', source));",
    },
    NodeGlobal {
        name: "exports",
        kind: "function",
        aliases: &[],
        summary: "`exports('name', fn)` makes `fn` an export of this resource. `exports.other.name(...)` calls an export of another resource, Lua or Node.",
        params: &[
            ("name", "string", false, "Export name."),
            (
                "fn",
                "function",
                false,
                "The function other resources call; may be async.",
            ),
        ],
        returns: "nil",
        example: "exports('price', (item) => 100); const balance = exports.bank.balance(1);",
    },
    NodeGlobal {
        name: "Citizen",
        kind: "value",
        aliases: &[],
        summary: "An object with trace(text) (prints a line), wait (Wait), setTick and clearTick.",
        params: &[],
        returns: "table",
        example: "Citizen.trace('ready');",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_gets_server_and_shared_functions_but_not_its_own() {
        assert_eq!(runtimes("GetPlayerName", "server"), ["lua", "node"]);
        assert_eq!(runtimes("TriggerEvent", "shared"), ["lua", "node"]);
        assert_eq!(runtimes("SetEntityCoords", "client"), ["lua"]);
        for name in NOT_ON_NODE {
            assert_eq!(runtimes(name, "shared"), ["lua"], "{name}");
        }
        for g in NODE_GLOBALS {
            assert!(g.kind == "function" || g.kind == "value", "{}", g.name);
            assert!(g.kind == "function" || g.params.is_empty(), "{}", g.name);
        }
    }
}
