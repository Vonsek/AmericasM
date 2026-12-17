# appearance-check

An in-game check of the illenium-appearance / fivem-appearance exports that
`americasm-appearance` provides. Written as a FiveM resource (`fxmanifest.lua`) the way
qb-clothing style scripts call them, so it also checks the manifest conversion.

Copy the folder into `resources/`, then in `server.cfg`:

```
ensure americasm-appearance
ensure appearance-check
# Let client scripts change looks for free (FiveM clothing menus do). Leave it out on a
# roleplay server where looks change only in shops.
set appearance_client_changes true
```

In game: `/ac look`, `/ac top`, `/ac menu`, `/ac save`. Results show in chat and F8; the server
console prints what the server reads back.
