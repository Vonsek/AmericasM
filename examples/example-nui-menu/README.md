# example-nui-menu

Copy this directory into the test server's resource folder. Add `ensure example-nui-menu` to `server.cfg`.

Use a client with WebView2. Open `/nui_example` or use the default F3 mapping. Choose Position or Player ID and check the private reply on each client.

Reopen the menu and press Escape. Verify that movement and camera input return and that the other player's menu stays open. `ui/app.js` sends the action ID to `client/main.lua`. The server chooses whose information to return.
