# AmericasM 1.5.0

## Players

- Browse Internet and LAN servers from Quick Play in the Windows launcher. Keep favorites and recent addresses in the same window and use Direct Connect for private servers.
- A public listing can show **LISTED** when the server does not answer a direct status request. The displayed player count can come from the directory. A missing ping alone does not mean the server is down.
- The launcher and in-game browser share stricter address validation and status-reply checks. Use brackets around IPv6 addresses, for example `[::1]:30120`.

## Server owners

The launcher does not require public UDP status replies for an Internet listing. Keep your existing discovery policy. The [server guide](https://github.com/Vonsek/AmericasM/blob/v1.5.0/docs/SERVER_ADMIN_GUIDE.md) covers setup.

Automated tests cover address validation, reply matching and Quick Play layout. Joining a live game through the updated launcher and reconnecting from it still need confirmation.
