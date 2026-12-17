# Runbook: a new game build appears

Use this when players report a game build the launcher calls unknown.

1. **Fingerprint it.** On a PC with the new build:
   `americasm title-id "<path>\game_scarlett_master.exe" --name <version>`
   It prints the SHA-256, size, PE timestamp and a ready `[[build]]` entry.
2. **Check signatures.** Start the diag build and run `am-diag summary` on the
   recording. Every critical signature must resolve. If one does not, fix the
   pattern in the signature table first and ship a client release.
3. **Add the entry** to `title-builds.toml` with `status = "untested"`.
4. **Test in game**: join, drive, shoot, voice, reconnect. Save screenshots.
   Then change the status to `supported`.
5. **Sign it** with the release key (never copy the key elsewhere):
   `americasm sign-catalog title-builds.toml --key <release.key>`
   This writes `title-builds.toml.sig` and checks it right away.
6. **Publish** both files as assets on the `catalog` GitHub release (replace the
   old assets). Launchers pick them up at the next update check.
7. **Commit** the same `title-builds.toml` so the next client release carries it
   built in.

Use the same steps with `host-profiles.toml` when a host program changes its
executable name, mod folder or environment variables.

If a build breaks AmericasM, set `status = "unsupported"`. The launcher then shows a
warning before launch; servers with `title_policy = "require-known"` refuse it.
