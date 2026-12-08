# Legal Notice & Disclaimer

AmericasM is an independent, clean-room, open-source multiplayer networking framework, dedicated server, and sandboxed Lua 5.4 scripting engine written in Rust.

## No affiliation or endorsement

This project is not affiliated with, endorsed by, sponsored by, or connected to any game publisher, game developer, console manufacturer, or platform holder. Any third-party product names, file format extensions, or trademarks referenced by users remain the property of their respective owners.

## Clean-room repository contents

This repository contains only original Rust source code, generic Lua 5.4 example resources, and documentation. It contains none of the following:

- Proprietary game files, game assets, executables, libraries, or media
- Memory offsets, address tables, AOB byte signatures, or executable hashes for any commercial title
- Cryptographic keys, credentials, or decryption material for proprietary formats
- Emulator source code or console firmware
- DRM bypasses, anti-tamper circumvention, or online-service bypasses

Where the optional `americasm-aob` and `americasm-client-asi` crates support pattern scanning, all signature definitions are supplied externally at runtime by the user through a local TOML profile (`CTA_SIGNATURES_PATH` or `americasm-signatures.toml`).

## User responsibility

Users who integrate AmericasM with third-party software are solely responsible for supplying their own legally obtained software and for complying with all applicable laws, copyright regulations, end-user license agreements, and terms of service.

## License and warranty

The AmericasM core framework (`crates/`, `apps/`, `tools/`, and `docker/`) is distributed under the GNU Affero General Public License v3.0 or later ([LICENSE](LICENSE)). The default example resources (`resources/`) and LuaLS SDK stubs (`sdk/`) are licensed under the MIT License ([resources/LICENSE](resources/LICENSE), [sdk/LICENSE](sdk/LICENSE)). The software is provided "as is", without warranty of any kind, express or implied.
