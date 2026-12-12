# Hosting AmericasM on a Linux VPS

How the project's own test server runs (Ubuntu 24.04, systemd). It hosts the game server, the
masterlist and the web panel on one machine, next to other services that are left alone.
No addresses or secrets are in this file: put your own in the places marked `<…>`.

## Layout

| What | Where |
|---|---|
| Binaries | `/opt/americasm/bin/{americasm-server,americasm-webpanel,americasm-masterlist}` |
| Bundled resources | `/opt/americasm/resources` |
| Server data (db, `server_identity.key`, `server.toml`, backups) | `/var/lib/americasm/server` |
| Masterlist state | `/var/lib/americasm/masterlist` |
| Secrets (RCON password, admin token, masterlist owner token) | `/etc/americasm/{server,webpanel,masterlist}.env`, `root:americasm`, mode 640 |
| Units | `americasm-server`, `americasm-webpanel`, `americasm-masterlist` |

All three run as the system user `americasm` (no shell, no root) with `NoNewPrivileges` and
`ProtectSystem=strict`; each may write only its own data folder.

## Build

The server and web panel build from this repository, the masterlist from AmericasM-Ops
(`main`). On the VPS: `cargo build --release -p americasm-server -p americasm-webpanel` here and
`cargo build --release -p americasm-masterlist` in the Ops checkout. A private repository can be
sent as a git bundle (`git bundle create ops.bundle origin/main`, `scp`, then `git fetch`).

## Ports

| Port | Bound to | Open in the firewall |
|---|---|---|
| 30120/udp game | all | yes |
| 30122/tcp asset/resource HTTP | all | yes |
| 30123 admin API, 30125 RCON, 40120 built-in panel | 127.0.0.1 | no |
| 30121 web panel | docker bridge (reverse proxy in front) | bridge only |
| 30130 masterlist | all | bridge only (public through the reverse proxy) |

Reach the admin side with an SSH tunnel, e.g. `ssh -L 30123:127.0.0.1:30123 <host>`.

## server.toml (the parts that matter)

```toml
name = "AmericasM Test (Lucas)"
max_players = 8
tick_rate_hz = 25
visibility = "public-whitelisted"
public_endpoint = "<public-ip>:30120"
masterlist_url = "http://127.0.0.1:30130"
whitelist_ids = ["cta:<your identity>"]
rcon_bind = "127.0.0.1:30125"
admin_api_bind = "127.0.0.1:30123"
```

Unit start line: `americasm-server --non-interactive --config /var/lib/americasm/server/server.toml
--resources-dir /opt/americasm/resources`, `EnvironmentFile=/etc/americasm/server.env`.

## Moving an existing server here

Copy the old database and `server_identity.key` into `/var/lib/americasm/server` (owner
`americasm`, mode 600). Keeping the key keeps the server id, so players' clients still trust it;
the whitelist, characters and money come along with the database. A database named
`cta_server.db` is used as is.

## Checks after a change

1. `systemctl is-active americasm-masterlist americasm-server americasm-webpanel`
2. `ss -lunpt | grep -E ':3012|:30130|:40120'`: ports as in the table.
3. `curl https://<masterlist-host>/v1/servers` lists the server.
4. In the game: Home shows it as featured server; Connect joins (tested 2026-12-12).

## Backup and rollback

Before replacing anything, the old data, units and install tree were packed under
`/root/americasm-backup-YYYYMMDD/`. To go back to the old install:

1. `systemctl stop americasm-webpanel americasm-server americasm-masterlist`
2. `tar -xzf /root/americasm-backup-YYYYMMDD/systemd-units.tgz -C /`
3. `systemctl daemon-reload && systemctl start americasm-masterlist americasm-server americasm-webpanel`

The old binaries and data were left in place, so this needs nothing else. Game data backups:
see `SERVER_ADMIN_GUIDE.md` section 10.
