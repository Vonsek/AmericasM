# Server errors and how to fix them

<!-- Generated from apps/americasm-server/src/friendly_errors.rs. Edit the catalog there; a test checks this file matches. -->

When something goes wrong the server shows a code such as `AM-101` in its window, in the control panel and in `americasm-cli doctor`. Find the code below.

- 1xx: starting the server
- 2xx: resources (scripts)
- 3xx: the server list
- 4xx: platform features (bans, pure mode, screenshots, protected resources)

Script errors inside a resource (a Lua or JavaScript error with a file and line) are explained right under the error in the log.

## AM-101

**Another program already uses the server's port.**

How to fix: Close the other program (often a second copy of the server that is still running), or give this server another port in the config, for example 0.0.0.0:30130.

## AM-102

**The server isn't allowed to use the address in its config.**

How to fix: Use 0.0.0.0 with a port above 1024 (for example 0.0.0.0:30120) as the server address, or use an address that belongs to this computer.

## AM-103

**The config file named on the command line doesn't exist.**

How to fix: Check the path after --config, or start the server without --config: it then makes a server.cfg with good defaults.

## AM-104

**The config file has a mistake.**

How to fix: Open the file named in the message, go to the line it gives and fix that line. A missing quote or an unknown setting name is the usual cause.

## AM-105

**The database address in the config isn't valid.**

How to fix: Write it as mysql://user:password@host/name or postgres://user:password@host/name, or remove database_url to use the built-in database.

## AM-106

**The server can't reach its database.**

How to fix: Start the database server, check the address, user and password in database_url, or remove database_url to use the built-in database.

## AM-107

**The server can't open its own database file.**

How to fix: Make sure the server folder isn't read-only and that no other copy of the server is running from the same folder.

## AM-108

**The resources folder is missing.**

How to fix: Put the resources folder from the download next to americasm-server, or point resources_dir in the config to where it is.

## AM-109

**The server can't write files in its folder.**

How to fix: Move the server to a folder you own (for example Documents) or give your user write access to it. Program Files is read-only.

## AM-201

**A resource in the start list isn't in the resources folder.**

How to fix: Copy that resource's folder into resources, or switch it off in the control panel (Resources) or remove its line from the config.

## AM-202

**A resource needs another resource that isn't installed.**

How to fix: Install the resource it names as missing (from the Scripts page or its GitHub page), or switch off the resource that needs it.

## AM-203

**A resource needs a newer or older version of another resource.**

How to fix: Update the resource it depends on to the version it asks for, or use a version of this resource that fits the one you have.

## AM-204

**Two or more resources need each other, so none of them can start first.**

How to fix: Remove one of the dependencies from the resources named in the message. Usually one of them was edited by hand.

## AM-205

**A resource's manifest (resource.toml or fxmanifest.lua) has a mistake.**

How to fix: Open the manifest of the resource named in the message and fix the line it points to, or reinstall the resource.

## AM-206

**A resource's TypeScript didn't compile.**

How to fix: Fix the TypeScript error the message shows (file and line), or reinstall the resource.

## AM-207

**A resource hit a script error while starting.**

How to fix: Read the error line under it: it names the file and line. Update or reinstall the resource, or switch it off and ask its author.

## AM-208

**This server only runs signed resources, and this one isn't signed by a trusted key.**

How to fix: Install the signed version of the resource, add its author's key to resource_signing_pubkeys, or turn off require_signed_resources.

## AM-209

**A resource took too long and was stopped so the server keeps running smoothly.**

How to fix: Restart the resource from the control panel. If it happens again, update it or tell its author: it does too much work at once.

## AM-210

**A resource asked the database for a table that doesn't exist yet.**

How to fix: Usually the resource that creates the table (often a core resource) didn't start. Fix the first error in the log, then restart the server.

## AM-301

**The server list refused this server.**

How to fix: Read the reason in the message. Common causes: the name or description has words the list doesn't allow, or the server's ports can't be reached from the internet.

## AM-302

**The server can't reach the server list.**

How to fix: Check this computer's internet connection and firewall. Players can still join with the address; the server keeps trying.

## AM-401

**This player is banned from all AmericasM servers.**

How to fix: The player sees the reason and an appeal link. A server owner can switch the check off for a private server in the config. Only the AmericasM team adds or removes these bans.

## AM-402

**This server blocks client mods and the player runs one.**

How to fix: The message names the file. The player removes it and joins again. A server owner can lower or switch off pure mode ([pure] level) in the config.

## AM-403

**A screenshot request was refused.**

How to fix: Screenshots need the server's screenshot switch on, permission for the caller, an upload address on the server's allow list, and at least five seconds between requests for the same player.

## AM-410

**This server has no licence for a protected resource.**

How to fix: Buy or request the licence from the resource's creator and give them this server's id. The creator grants it, then restart the resource.

## AM-411

**A protected resource file is damaged or its key no longer fits.**

How to fix: Download the newest copy from the creator. If the creator replaced the key (to withdraw a leaked build), only the newest file works.
