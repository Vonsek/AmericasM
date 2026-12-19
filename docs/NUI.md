# NUI resource lifecycle

Stopping or restarting a resource removes its frame, focus leases, input preference,
registered callbacks and queued messages. The next eligible page regains focus.
Broadcasts and messages owned by another page keep their order, even when their JSON
is identical to a message from the stopped page.

A queued callback involves the sending page and the resource addressed by the URL.
Stopping either cancels the queued request. The browser bridge replies to the sender
with the original request ID, a failed result and the error `resource_stopped`.
A freshly registered page can accept new requests. The browser inbox holds up to
128 requests and rejects an overflow with `nui_callback_queue_overloaded`.

## Verification

Run `cargo test --locked -p americasm-nui`. The tests cover 100 mount and stop cycles
with a second page active, independent queue drains, case-insensitive URL targets,
cancellation replies, queue capacity and delivery order. The bridge tests use an
in-process queue without a browser window. They do not measure browser memory or
exercise callbacks already executing inside a script.
