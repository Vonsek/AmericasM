# Resource cleanup under load

A script host accepts up to 512 world operations per server step. An entity
spawn that cannot enter the host queue returns the empty entity ID to the
runtime and leaves the allocator and ownership records unchanged. A rejected
delete returns false and keeps the handle for a retry or resource stop.
The host logs a rate-limited `SCRIPT DROP` warning when admission fails.

When a resource stops, the host queues one delete per owned temporary vehicle,
prop and server ped. If those deletes cannot fit in this step, `SCRIPT CLEANUP`
reports the resource, deferred count and limit. Subsequent steps drain at most
512 operations each, in order. New work cannot overtake the deletes.
Persistent vehicles and props survive the stop. This cleanup is automatic for
resources that opt into entity spawning. No server setting is needed.

## Reproducing the checks

Run these tests from the workspace root.

```sh
cargo test --locked -p americasm-scripting --test resource_cleanup
cargo test --locked -p americasm-script-lua --test restart_cleanup
```

The host tests cover a full queue, retries, persistence, independent owners
and a stop with 1,024 entities. The Lua test loads the same resource in the
server and client runtimes, then restarts it 100 times with a full host queue.
It checks vehicle deletion, event handlers, timers, NUI callbacks, focus and
input. These checks cover resource lifetimes in memory. Process memory and
browser allocations require a separate live run.