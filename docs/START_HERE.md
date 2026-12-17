# Start here

Pick what you want to do. Each path takes a few minutes and needs no programming.

- [Host a server on my PC](#host-a-server-on-my-pc) (three clicks in the launcher)
- [Host a server on a VPS](#host-a-server-on-a-vps) (a rented Linux server, five commands)
- [My first script in 10 minutes](#my-first-script-in-10-minutes)
- [I have FiveM resources](#i-have-fivem-resources)
- [Something went wrong](#something-went-wrong)

## Host a server on my PC

You need Windows 10 or 11 and the AmericasM launcher ([AmericasM-Setup.exe](https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe)). The server itself does not need the game.

1. Open the launcher and click **Host a Server** on the left.
2. Choose **Easy**. (Choose **Advanced** if you want to pick the folder and type every number yourself.)
3. Give your server a name, pick what kind of server it is, pick how many players, and click **Create my server**.

The launcher downloads the server for your version, checks the download against the release's checksums, sets it up in `Documents\AmericasM Servers\<name>` and starts it. The server opens its own window: keep that window open while people play. Close the server with **Stop** in the launcher, or type `quit` in its window.

| Kind | What you get |
|---|---|
| Freeroam | Drive, explore and chat. |
| Roleplay | Characters, jobs, money, houses and cars (the ASX framework). |
| Game modes | Races, deathmatch and team deathmatch. Players press Page Up (or type /modes) to pick one; a vote picks the next round. |
| Empty | Nothing switched on. Build your own. |

Then, on your server's card in the launcher:

- **Join my server** starts the game and connects you.
- **Control panel** opens the server's control panel in your web browser, already signed in. There you change settings, switch scripts on and off, and see players. The panel only works from this PC.
- **Invite friends** copies your join code and your address, ready to paste in a chat.
- **Allow through firewall** adds a Windows Firewall rule so friends on your network can reach the server. Windows asks you first.
- **Update to x.y.z** shows up when the launcher is newer than your server. It stops the server (it saves first), downloads the new server package, checks its checksum and copies it in. Your config, database and own scripts stay as they are; every file it replaces is kept in `update-backup\<old version>` inside the server folder. Then it starts the server again.
- **Edit config** opens the server's config file (`server.cfg`) in Notepad. Every setting is explained in it.

**Join code.** While the server runs, its card shows its address and a join code such as `AM-K7QP-3XWD`. Friends type either one in the launcher's Direct Connect. The code stays the same between restarts. Public servers and private ones both get a code; a private server is still kept off the server list. To keep a private server completely offline (no code), put `join_code = false` under `[visibility]` in `server.toml`. A code finds your server, it doesn't open your router: friends over the internet still need the ports below.

**Friends over the internet.** Your router must send UDP port `30120` and TCP port `30122` to your PC ("port forwarding", see your router's manual). Some internet providers share one address between many homes (called CGNAT): then port forwarding can't work, and a VPS is the way to host.

**Without the launcher.** Download `americasm-windows-x86_64.zip` from the [latest release](https://github.com/Vonsek/AmericasM/releases/latest), unpack it into an empty folder and double-click `americasm-server.exe`. The first start opens the control panel in your browser with a setup page that asks the same questions (Easy or Advanced). Type `panel` in the server window for a new sign-in link at any time.

## Host a server on a VPS

A VPS is a Linux computer you rent by the month. It is always on and has its own internet address, so anyone can join. These commands are for Ubuntu 22.04 or later on a 64-bit Intel or AMD VPS (use `americasm-linux-aarch64` on an ARM VPS).

```sh
curl -LO https://github.com/Vonsek/AmericasM/releases/latest/download/americasm-linux-x86_64.tar.gz
tar -xzf americasm-linux-x86_64.tar.gz && cd americasm-linux-x86_64
./americasm-server --init --non-interactive --recipe freeroam --name "My Server"
sudo ufw allow 30120/udp && sudo ufw allow 30122/tcp
./americasm-server
```

`--recipe` can be `freeroam`, `rp` (roleplay) or `race`. Players join with your VPS address and port `30120`.

The control panel listens only on the VPS itself, never on the internet. To use it from your PC, connect with an SSH tunnel and open the link the server prints when you type `panel`:

```sh
ssh -L 40120:127.0.0.1:40120 you@your-vps-address
```

To keep the server running after you log out, and to start it again after a reboot, set it up as a service: see [VPS_HOSTING.md](VPS_HOSTING.md). Panels like Pterodactyl work too: see [PTERODACTYL.md](PTERODACTYL.md).

## My first script in 10 minutes

Scripts are called resources: a folder with a `resource.toml` and Lua (or JavaScript, C#, TypeScript) files. You need a server running on your PC (see above) and the `americasm-cli` program, which is in the same folder as the server.

1. In the server folder, make a new resource:

   ```sh
   americasm-cli new my-first-script --out-dir resources
   ```

2. Open `resources/my-first-script/server/main.lua` and add at the end:

   ```lua
   RegisterCommand("hello", function(source)
     NotifyPlayer(source, "Hello from my first script!")
   end, false)
   ```

3. Switch it on: in the control panel go to **Resources**, find `my-first-script` and tick **Starts with server**. (Or add `ensure my-first-script` to `server.cfg`.)
4. Let the server reload it each time you save:

   ```sh
   americasm-cli dev resources/my-first-script --token-file admin_token.txt
   ```

5. Join your server and type `/hello` in chat. Change the text in `main.lua`, save, and type `/hello` again: the new text shows without a restart.

Next: the full function list is in [AMERICASM_LUA_API.md](AMERICASM_LUA_API.md), and `americasm-cli new --help` lists more templates (`nui` for a web page in game, `rp-job` for a roleplay job, `ts` for TypeScript).

## I have FiveM resources

AmericasM reads `fxmanifest.lua` and `server.cfg`, and many FiveM scripts run unchanged. Put the resource folder in `resources` and start it like any other. To check a resource first, run `americasm-cli import-fivem <folder> --report`: it converts the manifest and shows how much of what the script calls AmericasM offers. What works and what doesn't is in [MIGRATING_FROM_FIVEM.md](MIGRATING_FROM_FIVEM.md) and [FIVEM_READINESS.md](FIVEM_READINESS.md).

## Something went wrong

- The server window and the control panel show problems with a code like `AM-101` and how to fix them. Every code is explained in [ERRORS.md](ERRORS.md).
- `americasm-cli doctor` checks the server folder (ports, resources, database, firewall) and says what to fix.
- Still stuck? Open an issue on [GitHub](https://github.com/Vonsek/AmericasM/issues) with what you did and what the server window says.
