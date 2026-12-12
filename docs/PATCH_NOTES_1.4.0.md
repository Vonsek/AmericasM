# AmericasM 1.4.0

## Server owners

- Create a server configuration with `americasm-server --init --non-interactive --preset rp-starter`. The explicit preset option refuses to overwrite an existing configuration.
- Choose `rp-starter` for character creation, jobs, shops and garages, `freeroam` for the F2 menu and temporary vehicles, or `blank-sandbox` to start without scripted resources.
- Use **Save for next start** in the standalone web panel or choose a startup preset on the built-in setup page. Back up the database before restarting. Reusing the database keeps saved characters, wallets and garages across modes.
- Servers with custom resource lists keep file-based control. Live controls and saved startup settings are separate.

Update the server and panel together. See the [starter guide](https://github.com/Vonsek/AmericasM/blob/v1.4.0/docs/SERVER_ADMIN_GUIDE.md#choose-a-starter).

Automated two-client tests cover resource selection and persistence across restarts. A live game session across all three presets is still pending.
