use std::{fs, path::Path, process::Command};

#[test]
fn cli_site_uses_the_same_bindings_and_resources_as_the_sdk() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = std::env::temp_dir().join(format!("americasm-site-test-{}", std::process::id()));
    let site = dir.join("site");
    let sdk = dir.join("generated");
    let output = Command::new(env!("CARGO_BIN_EXE_americasm-api-docgen"))
        .current_dir(root)
        .arg("--html-site")
        .arg(&site)
        .arg("--out-dir")
        .arg(&sdk)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["americasm_natives.lua", "americasm.d.ts"] {
        assert_eq!(
            fs::read(site.join("sdk").join(name)).unwrap(),
            fs::read(sdk.join(name)).unwrap(),
            "{name}"
        );
    }
    let api = fs::read_to_string(site.join("api.html")).unwrap();
    assert!(api.contains("SetPlayerRoutingBucket"));
    assert!(api.contains("RegisterNUICallback"));
    let examples = fs::read_to_string(site.join("examples.html")).unwrap();
    for name in [
        "freeroam",
        "race",
        "deathmatch-buckets",
        "job",
        "nui-menu",
        "custom-content",
    ] {
        assert!(examples.contains(&format!("example-{name}")), "{name}");
    }
    let mut pages = 0;
    for entry in fs::read_dir(&site).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "html") {
            continue;
        }
        pages += 1;
        let html = fs::read_to_string(&path).unwrap();
        let mut ids = std::collections::HashSet::new();
        for attr in html.split(" id=\"").skip(1) {
            let id = attr.split('"').next().unwrap();
            assert!(ids.insert(id), "duplicate {id} on {path:?}");
        }
        for attr in html
            .split(" href=\"")
            .skip(1)
            .chain(html.split(" src=\"").skip(1))
        {
            let href = attr.split('"').next().unwrap();
            if href.starts_with("https://") || href.starts_with("http://") {
                continue;
            }
            assert!(
                !href.is_empty() && href != "#" && !href.contains(".."),
                "{href}"
            );
            let (file, anchor) = href.split_once('#').unwrap_or((href, ""));
            let dest = if file.is_empty() {
                path.clone()
            } else {
                site.join(file)
            };
            assert!(dest.is_file(), "{path:?} -> {href}");
            if !anchor.is_empty() {
                let content = fs::read_to_string(dest).unwrap();
                assert!(
                    content.contains(&format!(" id=\"{anchor}\"")),
                    "{path:?} -> {href}"
                );
            }
        }
    }
    assert_eq!(pages, 10);
    // Files for AI assistants.
    let index = fs::read_to_string(site.join("llms.txt")).unwrap();
    assert!(index.starts_with("# AmericasM\n"));
    for slug in ["api", "modding-sdk", "migrating-from-fivem", "compatibility", "server-admin", "ai-agents"] {
        assert!(index.contains(&format!("/{slug}.md")), "{slug}");
        let md = fs::read_to_string(site.join(format!("{slug}.md"))).unwrap();
        assert!(!md.contains("](./") && !md.contains("](../"), "{slug} keeps relative repo links");
    }
    let full = fs::read_to_string(site.join("llms-full.txt")).unwrap();
    assert!(full.contains("RegisterNetEvent") && full.contains("Starter prompt"));
    let json: serde_json::Value = serde_json::from_str(&fs::read_to_string(site.join("americasm-api.json")).unwrap()).unwrap();
    assert_eq!(json["functions"][0]["maturity"], "implemented");
    assert!(site.join("AGENTS.md").is_file());
    assert!(!examples.contains("exploit-proof"));
    assert!(!examples.contains("receive the arena loadout"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guide_links_stay_in_the_site_and_text_is_escaped() {
    let html = americasm_api_docgen::markdown_to_html(
        "[MySQL](../docs/FIVEM_READINESS.md#mysql)\n\n[Guide](MODDING_SDK.md#events)\n\n<unsafe>&",
    );
    assert!(
        html.contains(r#"href="compatibility.html#mysql""#),
        "{html}"
    );
    assert!(html.contains(r#"href="modding-sdk.html#events""#));
    assert!(html.contains("&lt;unsafe&gt;&amp;"));
    let html = americasm_api_docgen::markdown_to_html("[invalid](file:outside/FIVEM_READINESS.md)");
    assert!(!html.contains("href=\"file:"));
}
