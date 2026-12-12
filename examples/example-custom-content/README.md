# example-custom-content

Copy this directory into the test server's resource folder. Add `ensure example-custom-content` to `server.cfg`.

This is a catalog and placement template. There are no vehicle files or converted assets in this example. `/custom_list` prints placeholders from `shared/catalog.lua`.

Grant `example.props` only to a test operator. Run `/custom_props spawn` twice. Expect a single set of requests. Check that an ordinary player's `/custom_props clear` is denied, then clear as the operator.

The cone name comes from the API example. Verify the model in your build before expecting visible props. A returned network ID only confirms a request. To test custom streaming, supply a compatible asset you may redistribute, list it under `[stream].assets`, set its model in the catalog and check placement and removal on two cold clients.
