# AmericasM 1.3.0

## Server owners

- Give staff individual accounts and roles in the standalone web panel. Set `--accounts-file` to keep accounts across restarts. Keep the owner token private.
- Send a warning to one player, set a ban in minutes, and review recent joins and moderation actions. Filter the logs from desktop or a narrow screen.
- Start the server with `--supervise` to schedule restarts with a chat countdown. Crash retries are optional and off by default. Keep your existing process manager if it already handles restarts.
- Save whitelist enforcement in the server configuration before enabling recovery. A scheduled restart checks for a missing saved whitelist setting. A crash or manual stop can still lose runtime-only changes.

Update the server and standalone panel together. See the [staff panel guide](https://github.com/Vonsek/AmericasM/blob/v1.3.0/apps/americasm-webpanel/README.md) for setup and recovery.

## Players

The client keeps pending resource downloads across consecutive resource restarts. The fix has automated coverage. Repeated restarts with the updated game client and the in-game countdown still need live confirmation.
