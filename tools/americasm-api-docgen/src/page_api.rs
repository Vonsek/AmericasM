//! The messages between a page (NUI, DUI or the loading screen) and the client that hosts it,
//! from the page's side, and the globals the page script gives pages.

use crate::node_api::NodeGlobal;
use crate::shapes::{Field, f, o};

/// One message a page sends or gets.
pub struct PageMessage {
    pub name: &'static str,
    /// `pageToHost` or `hostToPage`.
    pub direction: &'static str,
    /// Which pages: `nui`, `dui`, `loadscreen`.
    pub pages: &'static [&'static str],
    pub description: &'static str,
    /// Empty when the message is whatever a script sent.
    pub fields: &'static [Field],
}

const ALL: &[&str] = &["nui", "dui", "loadscreen"];

/// As `crates/americasm-nui/src/host.rs` and `crates/americasm-client-asi/src/loadscreen.rs`
/// build and read them.
pub const PAGE_MESSAGES: &[PageMessage] = &[
    PageMessage {
        name: "callback",
        direction: "pageToHost",
        pages: ALL,
        description: "Calls a RegisterNUICallback handler: the page posts it to its parent window (an object or its JSON text). The compatibility page script sends it for fetch and XMLHttpRequest POSTs to https://<resource>/<callback>.",
        fields: &[
            f("callback", "string", "Callback name."),
            o(
                "reqId",
                "integer",
                "The page's own request id, sent back in the reply; defaults to 0.",
            ),
            o(
                "payload",
                "any",
                "Passed to the handler as its data; defaults to {}.",
            ),
            o(
                "target",
                "string",
                "Another resource whose callback to call, where that resource allows it; this page's own resource when left out.",
            ),
        ],
    },
    PageMessage {
        name: "reply",
        direction: "hostToPage",
        pages: ALL,
        description: "The answer to a callback, as a message event. The compatibility page script takes it before any page listener and resolves the fetch with it.",
        fields: &[
            f("__nuiReply", "boolean", "Always true."),
            f("reqId", "integer", "The callback's reqId."),
            f(
                "ok",
                "boolean",
                "False when the handler failed or its answer was not JSON.",
            ),
            f(
                "data",
                "any",
                "What the handler passed to cb; null when ok is false.",
            ),
        ],
    },
    PageMessage {
        name: "refusedReply",
        direction: "hostToPage",
        pages: ALL,
        description: "The answer to a callback that never reached a handler. The compatibility page script turns it into a response with that status and an empty body.",
        fields: &[
            f("__nuiReply", "boolean", "Always true."),
            f("reqId", "integer", "The callback's reqId."),
            f("ok", "boolean", "Always false."),
            f(
                "status",
                "integer",
                "403: the other resource does not take callbacks from this page; 404: no such resource or callback; 503: too many callbacks waiting.",
            ),
            f("empty", "boolean", "Always true."),
            f("data", "nil", "Always null."),
        ],
    },
    PageMessage {
        name: "scriptMessage",
        direction: "hostToPage",
        pages: ALL,
        description: "What SendNUIMessage (nui), SendDuiMessage (dui) or SendLoadingScreenMessage (loadscreen) sent, unchanged, as a message event's data.",
        fields: &[],
    },
    PageMessage {
        name: "americasm:loading",
        direction: "hostToPage",
        pages: &["loadscreen"],
        description: "The client's join progress, as a message event, when it changes and once a second.",
        fields: &[
            f("type", "string", "Always \"americasm:loading\"."),
            f(
                "stage",
                "string",
                "\"resources\", \"world\", \"spawn\" or \"done\".",
            ),
            f("text", "string", "What the client is doing, for display."),
            f("fraction", "number", "Progress, 0 to 1."),
            f("elapsed", "number", "Seconds since the page opened."),
            f("done", "boolean", "True once the player is in the world."),
        ],
    },
    PageMessage {
        name: "loadProgress",
        direction: "hostToPage",
        pages: &["loadscreen"],
        description: "The same progress in the shape common loading screens read, sent with americasm:loading.",
        fields: &[
            f("eventName", "string", "Always \"loadProgress\"."),
            f("loadFraction", "number", "Progress, 0 to 1."),
        ],
    },
];

/// Globals the compatibility page script (include it as a page's first script) defines.
pub const PAGE_GLOBALS: &[NodeGlobal] = &[NodeGlobal {
    name: "GetParentResourceName",
    kind: "function",
    aliases: &[],
    summary: "The name of the resource that owns the page, read from the page's path.",
    params: &[],
    returns: "string",
    example: "fetch(`https://${GetParentResourceName()}/close`, { method: 'POST', body: '{}' });",
}];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_name_their_direction_and_pages() {
        for m in PAGE_MESSAGES {
            assert!(
                m.direction == "pageToHost" || m.direction == "hostToPage",
                "{}",
                m.name
            );
            assert!(!m.pages.is_empty(), "{}", m.name);
            assert!(m.pages.iter().all(|p| ALL.contains(p)), "{}", m.name);
        }
        let refused = PAGE_MESSAGES
            .iter()
            .find(|m| m.name == "refusedReply")
            .unwrap();
        assert!(refused.fields.iter().any(|x| x.name == "status"));
    }
}
