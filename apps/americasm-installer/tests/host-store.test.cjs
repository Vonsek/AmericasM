const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const read = file => fs.readFileSync(path.join(__dirname, file), 'utf8');

test('Host links the existing catalog and the panel search fragment', () => {
    const pages = read('../src/launcher/pages.rs');
    assert.match(pages, /Page::Host => host_page/);
    const host = read('../src/launcher/host_page.rs');
    assert.match(host, /Id::Nav\(Page::Store\)/);
    assert.match(host, /Id::HostScripts/);
    const fragment = read('../src/server_host.rs').match(/http:\/\/127\.0\.0\.1:\{port\}\/#[\w-]+/)[0].split('#')[1];
    assert.ok(read('../../americasm-server/src/admin_http.rs').includes('id="' + fragment + '" type="search"'));
});
