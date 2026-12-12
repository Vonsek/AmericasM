# Running the AmericasM staff panel

Start in the server's working directory. Keep both HTTP listeners on loopback. The standalone panel handles staff accounts. Its upstream server token grants full control and belongs only to the operator.

## Start a supervised server

These PowerShell commands assume both executables are in the current folder and that the operator has already created two distinct private files containing random tokens. The API token file must match on both commands. Change the paths to match the installation.

```powershell
.\americasm-server.exe --config server.toml --supervise --web-panel-bind off --admin-api-bind 127.0.0.1:30123 --admin-api-token-file .\admin_token.txt
```

In a second terminal in the same folder, run

```powershell
.\americasm-webpanel.exe --bind 127.0.0.1:30125 --api-url http://127.0.0.1:30123 --api-token-file .\admin_token.txt --panel-token-file .\panel_owner.txt --accounts-file .\staff.accounts
```

Open [the panel](http://127.0.0.1:30125) and sign in with the panel owner token. Keep the token files, account file and its temporary files out of shared folders and source control. For access on another device use a private tunnel ending on loopback. The UI supports narrow screens. A narrow desktop window does not test the phone's network path.

## Delegate access

Create separate staff accounts under Admins. Each token must be unique and contain 16–256 visible ASCII characters. Use a randomly generated secret. The panel stores a digest and cannot show the token again. Changing or removing an account ends its existing panel sessions. Omitting `--accounts-file` makes managed accounts temporary.

| Role | Additional access |
| --- | --- |
| Viewer | Status, players, recent history and resource state |
| Moderator | Private warnings, kicks, bans, unbans and announcements |
| Admin | Resource actions, logs, audit, access controls, restart policy and backups |
| Superadmin | Console and staff accounts |

Players identifies the current session. A player may return under a different number. Check history by identity before acting. A warning receipt means the server queued the message. Check the recipient's chat to verify display. Ban durations are whole minutes. Permanent bans require an explicit choice in the panel.

The last 256 joins and moderation events are local to the server's SQLite database. With SQLite disabled, history lasts until shutdown. The panel's audit view also includes the server's audit receipts. A single action can have both a panel receipt and a server receipt. The HTTP result alone does not establish that the client displayed the effect.

## Restart safely

- Use `--supervise` when this server owns its restart policy. Omit it under an existing process manager. Unsupervised workers return HTTP 503 for restart controls.
- First verify the saved config, including whitelist enforcement. Adding an identity and enabling the whitelist are distinct changes. A runtime-only change can be lost when the process exits. G7 refuses a scheduled restart if it detects that a saved config would drop active enforcement. That check cannot protect against a crash or a manual stop.
- Recurring intervals run from worker startup or the last save. The worker sends chat notices at the configured remaining seconds. A stall crossing multiple warnings produces one up-to-date warning.
- **Restart in 5m** runs once, replacing the current countdown. A saved interval resumes on the next boot. **Cancel Schedule** clears the countdown and the saved interval.
- Recovery starts disabled. A crash retry waits for the configured backoff. The hourly budget counts crash retries during the current supervisor process. Scheduled restarts do not spend that budget. Exhaustion stops the supervisor. Inspect the error log before starting it again.
- The policy files are named after the CLI config path, for example `server.toml.schedule.json` and `server.toml.recovery.json`. Include them when moving the server. An invalid policy prevents supervised startup.
- To stop deliberately, type `quit` at the console. To test a scheduled restart, record the worker PID, observe the countdown from two players, verify that the PID changes and the crash count stays the same, then reconnect and check access and history.
