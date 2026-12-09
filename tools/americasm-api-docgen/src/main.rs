//! CLI binary for `americasm-api-docgen`.

#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "americasm-api-docgen",
    about = "Generate Markdown docs (AMERICASM_LUA_API.md), LuaLS stubs (americasm_natives.lua), and TypeScript declarations (americasm.d.ts)"
)]
struct Cli {
    /// Output directory where generated docs and stubs will be written.
    #[arg(long, default_value = "docs/generated")]
    out_dir: PathBuf,

    /// Optional resources directory containing `*/resource.toml` manifests with `[exports]`.
    #[arg(long)]
    resources_dir: Option<PathBuf>,
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let default_resources = PathBuf::from("resources");
    let resources_dir = match cli.resources_dir.as_deref() {
        Some(dir) => Some(dir),
        None if default_resources.is_dir() => Some(default_resources.as_path()),
        None => None,
    };

    let report = americasm_api_docgen::generate_docs(&cli.out_dir, resources_dir)?;
    println!(
        "Generated AMERICASM_LUA_API.md, americasm_natives.lua, americasm.d.ts (+ legacy CTA aliases): {} bindings, {} resources ({} exports) in {}",
        report.binding_count,
        report.resource_count,
        report.export_count,
        cli.out_dir.display()
    );
    Ok(())
}
