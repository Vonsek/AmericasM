//! CLI binary for `americasm-api-docgen`.

#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;

use americasm_api_docgen::{HtmlSiteConfig, generate_docs, generate_html_site};
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "americasm-api-docgen",
    about = "Generate Markdown docs (AMERICASM_LUA_API.md), LuaLS stubs (americasm_natives.lua), TypeScript declarations (americasm.d.ts), and optional Flat Industrial static HTML docs site (--html-site)"
)]
struct Cli {
    /// Output directory where generated Markdown docs and IDE stubs will be written.
    /// Defaults to `docs/generated` unless `--html-site` is specified alone.
    #[arg(long)]
    out_dir: Option<PathBuf>,

    /// Optional resources directory containing `*/resource.toml` manifests with `[exports]`.
    #[arg(long)]
    resources_dir: Option<PathBuf>,

    /// Generate a zero-dependency Flat Industrial static HTML/CSS/JS docs site in `<dir>`.
    #[arg(long)]
    html_site: Option<PathBuf>,

    /// Directory containing source Markdown guides (`MODDING_SDK.md`, `MIGRATING_FROM_FIVEM.md`, `SERVER_ADMIN_GUIDE.md`).
    #[arg(long, default_value = "docs")]
    docs_dir: PathBuf,

    /// Directory containing example gamemode resources (`examples/*/resource.toml`).
    #[arg(long, default_value = "examples")]
    examples_dir: PathBuf,
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let default_resources = PathBuf::from("resources");
    let resources_dir = match cli.resources_dir.as_deref() {
        Some(dir) => Some(dir.to_path_buf()),
        None if default_resources.is_dir() => Some(default_resources),
        None => None,
    };

    // Emit Markdown + IDE stubs when `--out-dir` is given or when `--html-site` is not set.
    let emit_out_dir = match (&cli.out_dir, &cli.html_site) {
        (Some(dir), _) => Some(dir.clone()),
        (None, None) => Some(PathBuf::from("docs/generated")),
        (None, Some(_)) => None,
    };

    if let Some(out_dir) = emit_out_dir {
        let report = generate_docs(&out_dir, resources_dir.as_deref())?;
        println!(
            "Generated AMERICASM_LUA_API.md, americasm_natives.lua, americasm.d.ts (+ legacy CTA aliases): {} bindings, {} resources ({} exports) in {}",
            report.binding_count,
            report.resource_count,
            report.export_count,
            out_dir.display()
        );
    }

    if let Some(site_dir) = cli.html_site {
        let config = HtmlSiteConfig {
            out_dir: site_dir.clone(),
            resources_dir,
            docs_dir: cli.docs_dir,
            examples_dir: cli.examples_dir.is_dir().then_some(cli.examples_dir),
        };
        let report = generate_html_site(&config)?;
        println!(
            "Generated static HTML docs site in {}: {} pages, {} bindings, {} exports, {} examples ({} total files)",
            site_dir.display(),
            report.pages_written,
            report.binding_count,
            report.export_count,
            report.example_count,
            report.written_files.len()
        );
    }

    Ok(())
}
