//! One table of the limits scripts can run into (4.0 E6, rule R6).
//!
//! `docs/LIMITS.md` is generated from this table (`UPDATE_LIMITS_DOC=1 cargo test -p
//! americasm-script-lua --test limits_doc_tests`) and a test fails when the file and the table
//! disagree. Scripts read a value with `GetLimit("name")`.

use crate::sandbox::{
    DEFAULT_HARD_BUDGET_US, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MEMORY_WARN_BYTES,
    DEFAULT_WARN_BUDGET_US, MAX_STRING_GSUB_REPL_BYTES, MAX_STRING_PATTERN_INPUT_LEN,
    MAX_STRING_PATTERN_LEN, MAX_STRING_PLAIN_INPUT_LEN, MAX_STRING_REP_BYTES,
};
use crate::{MAX_DB_CALLS_PER_TURN, MAX_NUI_CALLBACKS_PER_VM, MAX_THREADS_PER_VM};

/// What happens when a script goes past the limit.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LimitAction {
    /// Logged once in a while, nothing stops.
    Warn,
    /// The call is refused with a script error that names the limit.
    Refuse,
    /// The resource is stopped.
    Stop,
    /// The data is dropped, with a warning that names the limit.
    DropWithWarning,
}

impl LimitAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Warn => "warning",
            Self::Refuse => "script error",
            Self::Stop => "resource stopped",
            Self::DropWithWarning => "dropped, with a warning",
        }
    }
}

/// One row of the limits table.
pub struct Limit {
    pub name: &'static str,
    pub value: u64,
    pub unit: &'static str,
    pub action: LimitAction,
    pub note: &'static str,
}

/// Every script-visible limit. Order is the order in `docs/LIMITS.md`.
pub fn all() -> Vec<Limit> {
    vec![
        Limit {
            name: "tick_warn",
            value: DEFAULT_WARN_BUDGET_US,
            unit: "microseconds",
            action: LimitAction::Warn,
            note: "A slower call logs a rate-limited `SCRIPT HITCH` line (once per 10 s per resource, repeats are counted). Nothing is stopped.",
        },
        Limit {
            name: "runaway_server",
            value: DEFAULT_HARD_BUDGET_US,
            unit: "microseconds",
            action: LimitAction::Stop,
            note: "One server call that runs this long is a runaway and is aborted; the resource is stopped after 3 runaways in 60 s. Server owners can change it with `[scripting] watchdog_hard_us` (2000 to 60000000).",
        },
        Limit {
            name: "runaway_client",
            value: 1_000_000,
            unit: "microseconds",
            action: LimitAction::Stop,
            note: "A client tick that runs this long (the game has frozen) is aborted.",
        },
        Limit {
            name: "memory_warn",
            value: DEFAULT_MEMORY_WARN_BYTES as u64,
            unit: "bytes",
            action: LimitAction::Warn,
            note: "Lua memory of one resource; one `SCRIPT MEMORY` warning.",
        },
        Limit {
            name: "memory_hard",
            value: DEFAULT_MEMORY_LIMIT_BYTES as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "Lua memory of one resource; allocation fails with a memory error.",
        },
        Limit {
            name: "string_pattern_input",
            value: MAX_STRING_PATTERN_INPUT_LEN as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "Input of `string.find/match/gmatch/gsub` with a pattern. Patterns that could backtrack for very long are also refused (2^30 worst-case steps).",
        },
        Limit {
            name: "string_pattern_length",
            value: MAX_STRING_PATTERN_LEN as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "Length of a Lua pattern.",
        },
        Limit {
            name: "string_plain_input",
            value: MAX_STRING_PLAIN_INPUT_LEN as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "Input of `string.find(s, p, 1, true)`.",
        },
        Limit {
            name: "string_rep_output",
            value: MAX_STRING_REP_BYTES as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "Result of `string.rep` and `string.gsub`.",
        },
        Limit {
            name: "gsub_replacement",
            value: MAX_STRING_GSUB_REPL_BYTES as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "One replacement string of `string.gsub`.",
        },
        Limit {
            name: "event_payload",
            value: americasm_proto::MAX_EVENT_PAYLOAD_LEN as u64,
            unit: "bytes",
            action: LimitAction::DropWithWarning,
            note: "Client event payload on the wire (owned by the transport; larger payloads are logged with this limit's name).",
        },
        Limit {
            name: "nui_message",
            value: americasm_scripting::MAX_NUI_JSON_BYTES as u64,
            unit: "bytes",
            action: LimitAction::Refuse,
            note: "One NUI message as JSON.",
        },
        Limit {
            name: "nui_callbacks_per_tick",
            value: americasm_scripting::MAX_NUI_CALLBACKS_PER_TICK as u64,
            unit: "calls",
            action: LimitAction::DropWithWarning,
            note: "NUI callbacks handled per tick for one resource.",
        },
        Limit {
            name: "nui_callbacks_per_vm",
            value: MAX_NUI_CALLBACKS_PER_VM as u64,
            unit: "handlers",
            action: LimitAction::Refuse,
            note: "Registered NUI callbacks per resource.",
        },
        Limit {
            name: "threads_per_vm",
            value: MAX_THREADS_PER_VM as u64,
            unit: "threads",
            action: LimitAction::Refuse,
            note: "`CreateThread` threads alive per resource.",
        },
        Limit {
            name: "db_calls_per_turn",
            value: MAX_DB_CALLS_PER_TURN as u64,
            unit: "calls",
            action: LimitAction::Refuse,
            note: "Synchronous database calls in one server turn.",
        },
        Limit {
            name: "client_kvp_keys",
            value: americasm_scripting::MAX_CLIENT_KVP_KEYS_PER_RESOURCE as u64,
            unit: "keys",
            action: LimitAction::Refuse,
            note: "Client key-value entries per resource.",
        },
    ]
}

/// The value of limit `name`, for `GetLimit(name)`.
pub fn get(name: &str) -> Option<u64> {
    all().into_iter().find(|l| l.name == name).map(|l| l.value)
}

/// The text of `docs/LIMITS.md`.
pub fn render_markdown() -> String {
    let mut s = String::from(
        "# Script limits\n\n<!-- Generated from crates/americasm-script-lua/src/limits.rs. Do not edit by hand: run `UPDATE_LIMITS_DOC=1 cargo test -p americasm-script-lua --test limits_doc_tests`. -->\n\nEvery limit a script can run into. Scripts read a value with `GetLimit(\"name\")`. Slow scripts are warned, not stopped: only a call that runs for seconds is a runaway.\n\n| Name | Value | Unit | When passed | Notes |\n| --- | ---: | --- | --- | --- |\n",
    );
    for l in all() {
        s.push_str(&format!(
            "| `{}` | {} | {} | {} | {} |\n",
            l.name,
            l.value,
            l.unit,
            l.action.label(),
            l.note
        ));
    }
    s
}
