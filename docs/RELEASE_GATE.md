# Release gate (compatibility)

Run before every release. A release ships only when every line is checked.

- [ ] **Skew grid green**: `tools/ci/skew-grid.sh <last release> <previous release> HEAD`
      passes, or each red cell is an expected refusal with a clear message.
- [ ] **Signatures**: every critical signature resolves on every build listed as
      `supported` in `title-builds.toml` (diag build, `am-diag summary`).
- [ ] **Catalogs signed**: `host-profiles.toml` and `title-builds.toml` signed with
      `americasm sign-catalog` and attached to the release and to the `catalog`
      release.
- [ ] **Hosts**: VODKA and larp join, walk, drive and chat on the PC
      (screenshots); hosts marked "supported" on
      [COMPATIBILITY.md](COMPATIBILITY.md) still start.
- [ ] **Series S**: a Series S client joins and the server log shows `console="S"`.
- [ ] **Server on every OS**: CI is green for Windows, Linux x64, Linux arm64 and
      macOS; the Windows server smoke passed.
- [ ] **Old masterlist**: a masterlist built from the previous release still lists
      a server from this release.
