# AmericasM 3.6.3

## Players

- **Stuck story death screen after joining.** A player whose first character was swapped in before the world was ready could be stuck on the story's death screen. That character is now treated as the old one, so the death sequence is dropped.

## Resource developers

- **Globs in `nui.files` and `stream.assets`.** `resource.toml` now accepts `*`, `**` and `{a,b}` patterns in the NUI file list and the stream asset list too, the same as in the script lists.
- **Full `resource.toml` reference.** `docs/RESOURCE_TOML.md` lists every key.

Everything from 3.6.2 is included.
