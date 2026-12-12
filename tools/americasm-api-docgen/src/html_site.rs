//! Zero-dependency, Flat Industrial static HTML/CSS/JS documentation site generator
//! for `americasm-api-docgen --html-site <dir>`.
//!
//! Design & security invariants:
//! - Design #2 Flat Industrial Catalog (`DESIGN.md`): ZERO CSS `gradient(`, ZERO neon glow halos.
//! - Zero `innerHTML` / `outerHTML` / `insertAdjacentHTML` XSS sinks in generated JS.
//! - All HTML text is escaped; all internal links resolve cleanly within `<out_dir>`.
//! - Responsive desktop + mobile layout with collapsible sidebar.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use americasm_resources::ResourceManifest;
use americasm_scripting::{ApiDocEntry, BUILTIN_API_DOCS};

use crate::{ResourceExportsEntry, scan_resource_exports};

/// Configuration for generating the static documentation site.
#[derive(Clone, Debug)]
pub struct HtmlSiteConfig {
    pub out_dir: PathBuf,
    pub resources_dir: Option<PathBuf>,
    pub docs_dir: PathBuf,
    pub examples_dir: Option<PathBuf>,
}

/// Summary report returned after generating the static HTML site.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HtmlSiteReport {
    pub pages_written: usize,
    pub binding_count: usize,
    pub resource_count: usize,
    pub export_count: usize,
    pub example_count: usize,
    pub written_files: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
struct ScannedResourceMeta {
    name: String,
    version: String,
    description: String,
    api_version: u32,
    has_nui: bool,
    has_db: bool,
    has_stream: bool,
    has_client: bool,
    has_server: bool,
    readme: String,
}

#[derive(Clone, Copy)]
struct NavItem {
    href: &'static str,
    label: &'static str,
    group: &'static str,
}

const NAV_ITEMS: &[NavItem] = &[
    NavItem {
        href: "index.html",
        label: "Overview",
        group: "Start Here",
    },
    NavItem {
        href: "starter-framework.html",
        label: "Resource catalog",
        group: "Start Here",
    },
    NavItem {
        href: "examples.html",
        label: "Example Resources",
        group: "Start Here",
    },
    NavItem {
        href: "api.html",
        label: "Lua 5.4 API Reference",
        group: "Scripting & SDK",
    },
    NavItem {
        href: "modding-sdk.html",
        label: "Modding SDK",
        group: "Scripting & SDK",
    },
    NavItem {
        href: "sdk.html",
        label: "IDE Stubs (Lua & TS)",
        group: "Scripting & SDK",
    },
    NavItem {
        href: "migrating-from-fivem.html",
        label: "Migrating from FiveM",
        group: "Scripting & SDK",
    },
    NavItem {
        href: "compatibility.html",
        label: "FiveM compatibility",
        group: "Scripting & SDK",
    },
    NavItem {
        href: "server-admin.html",
        label: "Server Admin Guide",
        group: "Platform & Ops",
    },
];

/// Generates the full static HTML/CSS/JS docs site into `config.out_dir`.
pub fn generate_html_site(config: &HtmlSiteConfig) -> io::Result<HtmlSiteReport> {
    fs::create_dir_all(config.out_dir.join("assets"))?;
    fs::create_dir_all(config.out_dir.join("sdk"))?;

    let resource_exports = match config.resources_dir.as_deref() {
        Some(dir) => scan_resource_exports(dir)?,
        None => Vec::new(),
    };
    let bundled_resources = match config.resources_dir.as_deref() {
        Some(dir) => scan_resource_metas(dir)?,
        None => Vec::new(),
    };
    let example_resources = match config.examples_dir.as_deref() {
        Some(dir) => scan_resource_metas(dir)?,
        None => Vec::new(),
    };

    let export_count: usize = resource_exports
        .iter()
        .map(|r| r.server.len() + r.client.len())
        .sum();

    let mut written_files = Vec::new();

    // Build both downloads from this run's export scan, even with stale checkout stubs.
    let lua_stub = crate::render_luals_meta_with_exports(BUILTIN_API_DOCS, &resource_exports);
    let ts_stub = crate::render_typescript_dts_with_exports(BUILTIN_API_DOCS, &resource_exports);
    write_tracked(
        &config.out_dir.join("sdk/americasm_natives.lua"),
        &lua_stub,
        &mut written_files,
    )?;
    write_tracked(
        &config.out_dir.join("sdk/americasm.d.ts"),
        &ts_stub,
        &mut written_files,
    )?;

    // 2. Write Flat Industrial stylesheet and XSS-safe JS.
    write_tracked(
        &config.out_dir.join("assets/style.css"),
        include_str!("site.css"),
        &mut written_files,
    )?;
    write_tracked(
        &config.out_dir.join("assets/app.js"),
        include_str!("site.js"),
        &mut written_files,
    )?;

    let guide = |file: &str| -> io::Result<String> {
        let path = config.docs_dir.join(file);
        let source = fs::read_to_string(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        Ok(render_guide(&source, ""))
    };

    // 4. Render all HTML pages.
    let index_body = render_index_body(
        BUILTIN_API_DOCS.len(),
        export_count,
        bundled_resources.len(),
        example_resources.len(),
    );
    let api_body = render_api_body(BUILTIN_API_DOCS, &resource_exports);
    let starter_body = render_starter_framework_body(&bundled_resources);
    let mut examples_body = render_examples_body(&example_resources);
    examples_body.push_str(r#"<section id="fivem-style" class="panel"><h2>FiveM-style resource</h2><p>Source folder <code>docs/examples/fivem-style-resource/</code></p>"#);
    examples_body.push_str(&guide("examples/fivem-style-resource/README.md")?);
    examples_body.push_str("</section>");
    let sdk_body = render_sdk_body(
        BUILTIN_API_DOCS.len(),
        export_count,
        lua_stub.lines().count(),
        ts_stub.lines().count(),
    );

    let pages = [
        (
            "index.html",
            "AmericasM Documentation",
            "Server-owner and modder documentation for the AmericasM multiplayer platform.",
            index_body,
        ),
        (
            "api.html",
            "Lua 5.4 API Reference",
            "Searchable AmericasM Lua 5.4 built-in natives and bundled resource exports.",
            api_body,
        ),
        (
            "modding-sdk.html",
            "Modding & Scripting SDK",
            "Resource manifests, sandboxed Lua 5.4 runtime, strict-CSP WebView2 NUI, and VFS streaming.",
            guide("MODDING_SDK.md")?,
        ),
        (
            "migrating-from-fivem.html",
            "Migrating from FiveM",
            "Map fxmanifest.lua, events, callbacks, state bags, SQLite WAL, and ACE permissions to AmericasM.",
            guide("MIGRATING_FROM_FIVEM.md")?,
        ),
        (
            "server-admin.html",
            "Server Admin Guide",
            "Legacy guide. Check current server flags and server.example.toml before using these defaults. Storage and capacity guidance may be out of date.",
            guide("SERVER_ADMIN_GUIDE.md")?,
        ),
        (
            "compatibility.html",
            "FiveM compatibility",
            "Check resource compatibility and limitations before importing a project.",
            guide("FIVEM_READINESS.md")?,
        ),
        (
            "starter-framework.html",
            "Resource catalog",
            "Inspect installed resource manifests and choose what to enable.",
            starter_body,
        ),
        (
            "examples.html",
            "Example Gamemode Resources",
            "Check dependencies and commands before enabling a resource.",
            examples_body,
        ),
        (
            "sdk.html",
            "IDE Autocomplete & SDK Stubs",
            "Download LuaLS (americasm_natives.lua) and TypeScript (americasm.d.ts) editor stubs.",
            sdk_body,
        ),
    ];

    let mut pages_written = 0usize;
    for (filename, title, subtitle, body) in &pages {
        let html = render_page_shell(filename, title, subtitle, body);
        write_tracked(&config.out_dir.join(filename), &html, &mut written_files)?;
        pages_written += 1;
    }

    Ok(HtmlSiteReport {
        pages_written,
        binding_count: BUILTIN_API_DOCS.len(),
        resource_count: resource_exports.len(),
        export_count,
        example_count: example_resources.len(),
        written_files,
    })
}

fn write_tracked(path: &Path, content: &str, written: &mut Vec<PathBuf>) -> io::Result<()> {
    fs::write(path, content)?;
    written.push(path.to_path_buf());
    Ok(())
}

fn scan_resource_metas(dir: &Path) -> io::Result<Vec<ScannedResourceMeta>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join("resource.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest = ResourceManifest::load(&manifest_path).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", manifest_path.display()),
            )
        })?;
        let readme = match fs::read_to_string(path.join("README.md")) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        out.push(ScannedResourceMeta {
            name: manifest.resource.name,
            version: manifest.resource.version,
            description: manifest.resource.description,
            api_version: manifest.resource.api_version,
            has_nui: manifest.nui.page.is_some() || !manifest.nui.files.is_empty(),
            has_db: manifest.capabilities.db,
            has_stream: !manifest.stream.assets.is_empty() || !manifest.stream.dirs.is_empty(),
            has_client: !manifest.scripts.client.is_empty(),
            has_server: !manifest.scripts.server.is_empty(),
            readme,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn render_page_shell(active_href: &str, title: &str, subtitle: &str, body_html: &str) -> String {
    let mut nav_html = String::new();
    let mut current_group = "";
    for item in NAV_ITEMS {
        if item.group != current_group {
            if !current_group.is_empty() {
                nav_html.push_str("</ul>");
            }
            current_group = item.group;
            nav_html.push_str(&format!(
                "<div class=\"nav-group-label\">{}</div><ul class=\"nav-list\">",
                escape_html(current_group)
            ));
        }
        let active_cls = if item.href == active_href {
            " class=\"nav-link active\" aria-current=\"page\""
        } else {
            " class=\"nav-link\""
        };
        nav_html.push_str(&format!(
            "<li><a href=\"{}\"{}>{}</a></li>",
            item.href,
            active_cls,
            escape_html(item.label)
        ));
    }
    if !current_group.is_empty() {
        nav_html.push_str("</ul>");
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{title_esc} — AmericasM Docs</title>
  <link rel="stylesheet" href="assets/style.css">
</head>
<body>
  <header class="topbar">
    <div class="topbar-left">
      <button type="button" class="menu-toggle" id="menuToggle" aria-controls="sidebar" aria-label="Toggle navigation" aria-expanded="false">Menu</button>
      <a class="brand" href="index.html">
        <span class="brand-badge">AM</span>
        <span class="brand-name">AmericasM</span>
        <span class="brand-tag">v{version}</span>
      </a>
    </div>
    <nav class="topbar-links" aria-label="Primary quick links">
      <a href="api.html">API</a>
      <a href="examples.html">Examples</a>
      <a href="sdk.html">SDK</a>
      <a href="server-admin.html">Server Admin</a>
    </nav>
  </header>

  <div class="layout">
    <aside class="sidebar" id="sidebar" aria-label="Documentation sections">
      {nav_html}
      <div class="sidebar-footer">
        <span class="badge badge-ok">Offline reference</span>
        <span class="muted">Generated by americasm-api-docgen</span>
      </div>
    </aside>

    <main class="content">
      <div class="page-header">
        <h1>{title_esc}</h1>
        <p class="page-subtitle">{subtitle_esc}</p>
      </div>
      {body_html}
      <footer class="page-footer">
        <span>AmericasM Multiplayer Platform Documentation</span>
        <span>Generated from the local checkout</span>
      </footer>
    </main>
  </div>

  <script src="assets/app.js" defer></script>
</body>
</html>
"#,
        version = env!("CARGO_PKG_VERSION"),
        title_esc = escape_html(title),
        subtitle_esc = escape_html(subtitle),
        nav_html = nav_html,
        body_html = body_html
    )
}

fn render_index_body(
    binding_count: usize,
    export_count: usize,
    bundled_count: usize,
    example_count: usize,
) -> String {
    format!(
        r#"<section class="stats-grid">
  <div class="stat-card">
    <div class="stat-label">Lua API entries</div>
    <div class="stat-value">{binding_count}</div>
    <div class="stat-note">From Rust API metadata</div>
  </div>
  <div class="stat-card">
    <div class="stat-label">Resource Exports</div>
    <div class="stat-value">{export_count}</div>
    <div class="stat-note">Typed server &amp; client exports</div>
  </div>
  <div class="stat-card">
    <div class="stat-label">Bundled Resources</div>
    <div class="stat-value">{bundled_count}</div>
    <div class="stat-note">Manifests found on disk</div>
  </div>
  <div class="stat-card">
    <div class="stat-label">Example resources</div>
    <div class="stat-value">{example_count}</div>
    <div class="stat-note">Ready to inspect locally</div>
  </div>
</section>

<section class="card-grid">
  <a class="nav-card" href="api.html">
    <div class="card-kicker">Reference</div>
    <h2>Lua 5.4 Scripting API</h2>
    <p>Search documented natives and bundled resource export with parameter tables, return types, side badges, and copyable examples.</p>
  </a>
  <a class="nav-card" href="examples.html">
    <div class="card-kicker">Gamemodes</div>
    <h2>{example_count} example resources</h2>
    <p>Follow a server event, draw a checkpoint or open a WebView2 menu. Each example includes its source and test instructions.</p>
  </a>
  <a class="nav-card" href="starter-framework.html">
    <div class="card-kicker">Server owners</div>
    <h2>Resource catalog</h2>
    <p>Check API versions, client and server scripts, UI and storage requirements before enabling a resource.</p>
  </a>
  <a class="nav-card" href="modding-sdk.html">
    <div class="card-kicker">Development</div>
    <h2>Build a resource</h2>
    <p>Write a manifest, connect events and choose which scripts run on the client and server.</p>
  </a>
  <a class="nav-card" href="sdk.html">
    <div class="card-kicker">Editor setup</div>
    <h2>Lua and TypeScript</h2>
    <p>Download declarations built alongside this API reference.</p>
  </a>
  <a class="nav-card" href="migrating-from-fivem.html">
    <div class="card-kicker">Migration</div>
    <h2>Migrating from FiveM</h2>
    <p>Convert fxmanifest.lua, events, callbacks, state bags, SQLite WAL queries, and ACE permissions cleanly to AmericasM.</p>
  </a>
  <a class="nav-card" href="server-admin.html">
    <div class="card-kicker">Operations</div>
    <h2>Dedicated Server Admin</h2>
    <p>Review server configuration, admin commands and identity permissions.</p>
  </a>
</section>

<section class="panel">
  <h2>Check your resources</h2>
  <p>Validate bundled resources, examples, or your own resource folder with <code>americasm-cli</code> before starting the server:</p>
  <pre><code>cargo run -p americasm-cli -- validate resources
cargo run -p americasm-cli -- validate examples
cargo run --locked -p americasm-api-docgen -- --html-site target/docs-site</code></pre>
</section>"#
    )
}

fn render_api_body(entries: &[ApiDocEntry], resource_exports: &[ResourceExportsEntry]) -> String {
    let mut by_cat: BTreeMap<&str, Vec<&ApiDocEntry>> = BTreeMap::new();
    for entry in entries {
        by_cat.entry(entry.category).or_default().push(entry);
    }

    let mut out = String::new();
    out.push_str(
        r##"<section class="api-toolbar panel">
  <div class="toolbar-row">
    <label class="sr-only" for="apiSearch">Search API bindings</label>
    <input id="apiSearch" class="search-input" type="search" placeholder="Filter natives, exports, or descriptions (e.g. RoutingBucket, Money, NUI)..." autocomplete="off">
    <div class="filter-pills" role="group" aria-label="Filter by runtime side">
      <button type="button" class="pill active" data-side-filter="all">All</button>
      <button type="button" class="pill" data-side-filter="shared">Shared</button>
      <button type="button" class="pill" data-side-filter="server">Server</button>
      <button type="button" class="pill" data-side-filter="client">Client</button>
    </div>
  </div>
  <div class="toolbar-meta">
    <span id="apiCount" class="mono" role="status">All entries</span>
    <span class="muted">Source: <code>americasm_scripting::BUILTIN_API_DOCS</code> + <code>resources/*/resource.toml</code></span>
  </div>
</section>

<div class="no-results" id="noResults" hidden>
  <p>No matches. Check the spelling or search all scripts.</p>
  <button type="button" class="btn" id="clearFilters">Clear filters</button>
</div>
<nav class="cat-jump" aria-label="API categories">
"##,
    );

    for cat in by_cat.keys() {
        let slug = slugify(cat);
        out.push_str(&format!(
            "  <a class=\"cat-chip\" href=\"#cat-{slug}\">{}</a>\n",
            escape_html(cat)
        ));
    }
    if !resource_exports.is_empty() {
        out.push_str("  <a class=\"cat-chip cat-chip-accent\" href=\"#resource-exports\">Resource Exports</a>\n");
    }
    out.push_str("</nav>\n\n");

    for (cat, list) in &by_cat {
        let slug = slugify(cat);
        out.push_str(&format!(
            "<section class=\"api-category\" id=\"cat-{slug}\" data-api-category>\n  <h2>{}</h2>\n",
            escape_html(cat)
        ));
        for e in list {
            let sig_args = e
                .params
                .iter()
                .map(|p| format!("{}: {}", p.name, p.lua_type))
                .collect::<Vec<_>>()
                .join(", ");
            let side_lower = e.side.to_ascii_lowercase();
            let side_badge_cls = match side_lower.as_str() {
                "server" => "badge-warn",
                "client" => "badge-blue",
                _ => "badge-ok",
            };
            let search_blob =
                format!("{} {} {} {}", e.name, e.category, e.side, e.summary).to_ascii_lowercase();

            out.push_str(&format!(
                "<article class=\"api-entry\" data-api-item data-side=\"{}\" data-search=\"{}\">\n",
                escape_html(&side_lower),
                escape_html(&search_blob)
            ));
            out.push_str(&format!(
                "  <div class=\"api-entry-head\">\n    <h3 class=\"api-sig\"><code>{}({}) &rarr; {}</code></h3>\n    <span class=\"badge {side_badge_cls}\">{}</span>\n  </div>\n",
                escape_html(e.name),
                escape_html(&sig_args),
                escape_html(e.returns),
                escape_html(e.side)
            ));
            out.push_str(&format!("  <p>{}</p>\n", escape_html(e.summary)));

            if !e.params.is_empty() {
                out.push_str("  <div class=\"table-wrap\"><table><thead><tr><th>Parameter</th><th>Type</th><th>Description</th></tr></thead><tbody>\n");
                for p in e.params {
                    out.push_str(&format!(
                        "    <tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td></tr>\n",
                        escape_html(p.name),
                        escape_html(p.lua_type),
                        render_inline(p.description)
                    ));
                }
                out.push_str("  </tbody></table></div>\n");
            }

            out.push_str(&format!(
                "  <pre><code>{}</code></pre>\n</article>\n",
                escape_html(e.example)
            ));
        }
        out.push_str("</section>\n\n");
    }

    if !resource_exports.is_empty() {
        out.push_str("<section class=\"api-category\" id=\"resource-exports\" data-api-category>\n  <h2>Bundled Resource Exports</h2>\n");
        for res in resource_exports {
            let res_slug = slugify(&res.resource);
            out.push_str(&format!(
                "  <div class=\"panel export-group\" id=\"exp-{res_slug}\">\n    <h3><code>{}</code> <span class=\"badge badge-muted\">v{}</span></h3>\n",
                escape_html(&res.resource),
                escape_html(&res.version)
            ));
            if !res.description.is_empty() {
                out.push_str(&format!("    <p>{}</p>\n", escape_html(&res.description)));
            }
            render_html_export_rows(&mut out, "server", &res.resource, &res.server);
            render_html_export_rows(&mut out, "client", &res.resource, &res.client);
            out.push_str("  </div>\n");
        }
        out.push_str("</section>\n");
    }

    out
}

fn render_html_export_rows(
    out: &mut String,
    side: &str,
    resource: &str,
    exports: &[americasm_resources::ExportSignatureDoc],
) {
    if exports.is_empty() {
        return;
    }
    let badge_cls = if side == "server" {
        "badge-warn"
    } else {
        "badge-blue"
    };
    for exp in exports {
        let params = exp.params.join(", ");
        let ret = if exp.returns.trim().is_empty() {
            "any"
        } else {
            exp.returns.trim()
        };
        let desc = if exp.description.trim().is_empty() {
            "-"
        } else {
            exp.description.trim()
        };
        let search_blob = format!("{resource} {} {side} {desc}", exp.name).to_ascii_lowercase();
        out.push_str(&format!(
            "    <article class=\"api-entry api-entry-compact\" data-api-item data-side=\"{side}\" data-search=\"{}\">\n\
             \x20\x20\x20\x20\x20\x20<div class=\"api-entry-head\">\n\
             \x20\x20\x20\x20\x20\x20\x20\x20<code class=\"api-sig\">exports[\"{}\"].{}({}) &rarr; {}</code>\n\
             \x20\x20\x20\x20\x20\x20\x20\x20<span class=\"badge {badge_cls}\">{side}</span>\n\
             \x20\x20\x20\x20\x20\x20</div>\n\
             \x20\x20\x20\x20\x20\x20<p>{}</p>\n\
             \x20\x20\x20\x20</article>\n",
            escape_html(&search_blob),
            escape_html(resource),
            escape_html(&exp.name),
            escape_html(&params),
            escape_html(ret),
            escape_html(desc)
        ));
    }
}

fn render_starter_framework_body(resources: &[ScannedResourceMeta]) -> String {
    let mut out = String::from(
        r#"<section class="panel">
  <p>This inventory lists discovered manifests. Check your server configuration and running resources to see which are active.</p>
  <h2>Available resources</h2>
  <div class="table-wrap">
    <table>
      <thead>
        <tr><th>Resource</th><th>Version</th><th>API</th><th>Features</th><th>Description</th></tr>
      </thead>
      <tbody>
"#,
    );

    for res in resources {
        let mut tags = Vec::new();
        if res.has_server {
            tags.push("<span class=\"badge badge-warn\">server</span>");
        }
        if res.has_client {
            tags.push("<span class=\"badge badge-blue\">client</span>");
        }
        if res.has_nui {
            tags.push("<span class=\"badge badge-ok\">nui</span>");
        }
        if res.has_db {
            tags.push("<span class=\"badge badge-muted\">sqlite</span>");
        }
        if res.has_stream {
            tags.push("<span class=\"badge badge-muted\">stream</span>");
        }
        let desc = if !res.description.is_empty() {
            res.description.as_str()
        } else {
            "Bundled AmericasM resource"
        };
        out.push_str(&format!(
            "        <tr><td><code>{}</code></td><td class=\"mono\">{}</td><td class=\"mono\">v{}</td><td class=\"tag-cell\">{}</td><td>{}</td></tr>\n",
            escape_html(&res.name),
            escape_html(&res.version),
            res.api_version,
            tags.join(" "),
            escape_html(desc)
        ));
    }

    out.push_str("      </tbody>\n    </table>\n  </div>\n</section>\n");
    out
}

fn render_examples_body(examples: &[ScannedResourceMeta]) -> String {
    let mut out = String::from(
        r#"<section class="panel">
  <h2>Try one resource at a time</h2>
  <p>Validate the examples with <code>cargo run -p americasm-cli -- validate examples</code>. Copy one example directory into the test server's <code>resources/</code> folder. Add its name to <code>enabled_resources</code> in <code>server.toml</code> or use the matching <code>ensure</code> directive in <code>server.cfg</code>.</p>
  <p>Use a private test world. Custom streaming needs separately supplied compatible assets.</p>
</section>

<section class="card-grid">
"#,
    );

    if examples.is_empty() {
        out.push_str(
            "<div class=\"panel\"><p>No example resources found. Run docgen with <code>--examples-dir examples</code>.</p></div>",
        );
    } else {
        for ex in examples {
            let mut tags = Vec::new();
            if ex.has_server {
                tags.push("<span class=\"badge badge-warn\">server</span>");
            }
            if ex.has_client {
                tags.push("<span class=\"badge badge-blue\">client</span>");
            }
            if ex.has_nui {
                tags.push("<span class=\"badge badge-ok\">nui</span>");
            }
            if ex.has_stream {
                tags.push("<span class=\"badge badge-muted\">stream</span>");
            }
            let guide = render_guide(&ex.readme, &format!("{}-", slugify(&ex.name)));
            out.push_str(&format!(
                r#"  <article class="panel example-card">
    <div class="api-entry-head">
      <h3><code>{}</code></h3>
      <span class="badge badge-muted">v{}</span>
    </div>
    <p>{}</p>
    <div class="tag-cell">{}</div>
    <pre><code>ensure {}</code></pre>
    <details><summary>Instructions and live checks</summary>{guide}</details>
  </article>
"#,
                escape_html(&ex.name),
                escape_html(&ex.version),
                escape_html(&ex.description),
                tags.join(" "),
                escape_html(&ex.name)
            ));
        }
    }

    out.push_str("</section>\n");
    out
}

fn render_sdk_body(
    binding_count: usize,
    export_count: usize,
    lua_lines: usize,
    ts_lines: usize,
) -> String {
    format!(
        r#"<section class="card-grid">
  <article class="panel">
    <div class="card-kicker">LuaLS (VS Code / Neovim)</div>
    <h2><code>americasm_natives.lua</code></h2>
    <p>LuaLS metadata for {binding_count} documented bindings and {export_count} resource exports ({lua_lines} lines).</p>
    <p><a class="btn btn-primary" href="sdk/americasm_natives.lua" download>Download americasm_natives.lua</a></p>
    <pre><code>// .vscode/settings.json
{{
  "Lua.runtime.version": "Lua 5.4",
  "Lua.workspace.library": ["sdk"]
}}</code></pre>
  </article>

  <article class="panel">
    <div class="card-kicker">TypeScript / JS Tooling</div>
    <h2><code>americasm.d.ts</code></h2>
    <p>Ambient TypeScript declarations for documented bindings and scanned resource exports ({ts_lines} lines).</p>
    <p><a class="btn btn-primary" href="sdk/americasm.d.ts" download>Download americasm.d.ts</a></p>
    <pre><code>// tsconfig.json
{{
  "compilerOptions": {{
    "types": ["./sdk/americasm.d.ts"]
  }}
}}</code></pre>
  </article>
</section>

<section class="panel">
  <h2>Regenerating Stubs &amp; Docs</h2>
  <p>Whenever you add new Rust bindings or <code>[exports]</code> in a <code>resource.toml</code>, regenerate both the IDE stubs and this static site from the single source of truth:</p>
  <pre><code>cargo run --locked -p americasm-api-docgen -- --html-site target/docs-site</code></pre>
</section>"#
    )
}

/// Minimal, deterministic, zero-dependency Markdown-to-HTML renderer.
/// Escapes raw HTML and maps repository links into the generated site.
pub fn markdown_to_html(md: &str) -> String {
    render_markdown(md, "")
}

// The page or example already supplies the title. Keep its anchor for incoming links.
fn render_guide(md: &str, prefix: &str) -> String {
    let (anchor, body) = match md.trim_start().split_once('\n') {
        Some((heading, body)) if heading.starts_with("# ") => (
            format!(r#" id="{prefix}{}""#, slugify(heading[2..].trim())),
            body,
        ),
        _ => (String::new(), md),
    };
    format!(
        r#"<div class="doc-prose"{anchor}>{}</div>"#,
        render_markdown(body, prefix)
    )
}

fn render_markdown(md: &str, prefix: &str) -> String {
    let lines: Vec<&str> = md.lines().collect();
    let mut out = String::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code blocks
        if trimmed.starts_with("```") {
            let lang = trimmed.trim_start_matches('`').trim();
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                code_lines.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1; // consume closing fence
            }
            if lang.is_empty() {
                out.push_str("<pre><code>");
            } else {
                out.push_str(&format!("<pre><code class=\"lang-{}\">", escape_html(lang)));
            }
            out.push_str(&escape_html(&code_lines.join("\n")));
            out.push_str("</code></pre>\n");
            continue;
        }

        // Horizontal rule
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }

        // Headings (# .. ####)
        if let Some((level, text)) = parse_heading(trimmed) {
            let slug = format!("{prefix}{}", slugify(text));
            out.push_str(&format!(
                "<h{level} id=\"{slug}\">{}</h{level}>\n",
                render_inline(text)
            ));
            i += 1;
            continue;
        }

        // Blockquotes
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                let inner = lines[i].trim().trim_start_matches('>').trim();
                quote_lines.push(render_inline(inner));
                i += 1;
            }
            out.push_str(&format!(
                "<blockquote><p>{}</p></blockquote>\n",
                quote_lines.join(" ")
            ));
            continue;
        }

        // Markdown tables
        if trimmed.starts_with('|')
            && i + 1 < lines.len()
            && is_table_separator(lines[i + 1].trim())
        {
            let headers = split_table_row(trimmed);
            i += 2; // skip header + separator
            out.push_str("<div class=\"table-wrap\"><table><thead><tr>");
            for h in &headers {
                out.push_str(&format!("<th>{}</th>", render_inline(h)));
            }
            out.push_str("</tr></thead><tbody>\n");
            while i < lines.len() && lines[i].trim().starts_with('|') {
                let cells = split_table_row(lines[i].trim());
                out.push_str("<tr>");
                for c in &cells {
                    out.push_str(&format!("<td>{}</td>", render_inline(c)));
                }
                out.push_str("</tr>\n");
                i += 1;
            }
            out.push_str("</tbody></table></div>\n");
            continue;
        }

        // Unordered list
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            out.push_str("<ul>\n");
            while i < lines.len() {
                let lt = lines[i].trim();
                if let Some(rest) = lt.strip_prefix("- ").or_else(|| lt.strip_prefix("* ")) {
                    out.push_str(&format!("  <li>{}</li>\n", render_inline(rest)));
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str("</ul>\n");
            continue;
        }

        // Ordered list
        if is_ordered_list_item(trimmed).is_some() {
            out.push_str("<ol>\n");
            while i < lines.len() {
                let lt = lines[i].trim();
                if let Some(rest) = is_ordered_list_item(lt) {
                    out.push_str(&format!("  <li>{}</li>\n", render_inline(rest)));
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str("</ol>\n");
            continue;
        }

        // Paragraph
        let mut para = Vec::new();
        while i < lines.len() {
            let lt = lines[i].trim();
            if lt.is_empty()
                || lt.starts_with('#')
                || lt.starts_with("```")
                || lt.starts_with('>')
                || lt.starts_with("- ")
                || lt.starts_with("* ")
                || lt.starts_with('|')
                || lt == "---"
                || is_ordered_list_item(lt).is_some()
            {
                break;
            }
            para.push(render_inline(lt));
            i += 1;
        }
        if !para.is_empty() {
            out.push_str(&format!("<p>{}</p>\n", para.join(" ")));
        }
    }

    out
}

fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &line[hashes..];
        if let Some(text) = rest.strip_prefix(' ') {
            return Some((hashes, text.trim()));
        }
    }
    None
}

fn is_table_separator(line: &str) -> bool {
    line.starts_with('|')
        && line.contains('-')
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix('|')
        && !rest.ends_with('\\')
    {
        s = rest;
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
        } else if ch == '|' {
            cells.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

fn is_ordered_list_item(line: &str) -> Option<&str> {
    let digit_count = line.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 {
        return None;
    }
    let rest = &line[digit_count..];
    rest.strip_prefix(". ").map(str::trim)
}

fn render_inline(input: &str) -> String {
    let mut out = String::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end) = input[i + 1..].find('`')
        {
            let code = &input[i + 1..i + 1 + end];
            out.push_str("<code>");
            out.push_str(&escape_html(code));
            out.push_str("</code>");
            i += end + 2;
            continue;
        }

        // Bold: **...**
        if input[i..].starts_with("**")
            && let Some(end) = input[i + 2..].find("**")
        {
            let inner = &input[i + 2..i + 2 + end];
            out.push_str("<strong>");
            out.push_str(&render_inline(inner));
            out.push_str("</strong>");
            i += end + 4;
            continue;
        }

        // Links: [label](href)
        if bytes[i] == b'['
            && let Some(close_bracket) = input[i + 1..].find(']')
        {
            let after_bracket = i + 1 + close_bracket + 1;
            if after_bracket < bytes.len()
                && bytes[after_bracket] == b'('
                && let Some(close_paren) = input[after_bracket + 1..].find(')')
            {
                let label = &input[i + 1..i + 1 + close_bracket];
                let raw_href = &input[after_bracket + 1..after_bracket + 1 + close_paren];
                if let Some(href) = rewrite_doc_href(raw_href) {
                    out.push_str(&format!(
                        "<a href=\"{}\">{}</a>",
                        escape_html(&href),
                        render_inline(label)
                    ));
                } else {
                    out.push_str(&render_inline(label));
                }
                i = after_bracket + 1 + close_paren + 1;
                continue;
            }
        }

        // Regular UTF-8 char
        let ch = input[i..].chars().next().unwrap_or(' ');
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }

    out
}

/// Map repository paths to the flat output directory and keep heading fragments.
fn rewrite_doc_href(raw: &str) -> Option<String> {
    let href = raw.trim();
    if href.starts_with("https://") || href.starts_with("http://") || href.starts_with('#') {
        return Some(href.to_owned());
    }
    let (path, fragment) = href.split_once('#').unwrap_or((href, ""));
    if path.contains(':') {
        return None;
    }
    let path = path.to_ascii_lowercase();
    let page = match path.rsplit('/').next()? {
        "americasm_lua_api.md" | "cta_lua_api.md" => "api.html",
        "modding_sdk.md" => "modding-sdk.html",
        "migrating_from_fivem.md" => "migrating-from-fivem.html",
        "server_admin_guide.md" => "server-admin.html",
        "fivem_readiness.md" => "compatibility.html",
        "americasm_natives.lua" | "cta_natives.lua" => "sdk/americasm_natives.lua",
        "americasm.d.ts" => "sdk/americasm.d.ts",
        _ if path.contains("resources/") => "starter-framework.html",
        _ if path.ends_with("examples/fivem-style-resource/") => "examples.html#fivem-style",
        _ if path.contains("examples/") => "examples.html",
        _ => return None,
    };
    Some(if fragment.is_empty() {
        page.to_owned()
    } else {
        format!("{page}#{fragment}")
    })
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
