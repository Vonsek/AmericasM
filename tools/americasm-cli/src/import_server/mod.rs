//! Import a trusted FiveM server into a fresh, isolated directory.
mod config;
use std::{collections::BTreeSet, fs, io, path::Path, process::Command};

use crate::{
    ImportOutcome,
    compat_report::{analyse_resource, probe_known_globals},
    import_fivem,
    import_sql::import_sql,
};
use americasm_resources::{
    ResourceManifest,
    fxmanifest::{COMPAT_RESOURCE, alias_for_dependency},
};

/// Inspect the same bounded include tree as import without exposing connection values.
pub fn needs_mysql_export(source: &Path) -> io::Result<bool> {
    Ok(config::Config::read(&source.canonicalize()?)?.mysql)
}

fn check_entry(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("refusing Windows reparse point"));
        }
    }
    if !meta.is_dir() && !meta.is_file() {
        return Err(io::Error::other("refusing link or special file"));
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    check_entry(from)?;
    fs::create_dir(to)?;
    for item in fs::read_dir(from)? {
        let item = item?;
        let name = item.file_name();
        if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".env") {
            continue;
        }
        let path = item.path();
        check_entry(&path)?;
        if path.is_dir() {
            copy_tree(&path, &to.join(name))?;
        } else {
            fs::copy(path, to.join(name))?;
        }
    }
    Ok(())
}

fn stage(
    source: &Path,
    out: &Path,
    adapters: &Path,
    sql: Option<&Path>,
    script_characters: bool,
) -> io::Result<bool> {
    let mut cfg = config::Config::read(source)?;
    let resources = out.join("resources");
    copy_tree(&source.join("resources"), &resources)?;
    let report = import_fivem(&resources, false, false).map_err(io::Error::other)?;
    cfg.include_group_adapters(&resources, &report);
    let mut required: BTreeSet<_> = cfg.aliases.iter().map(|name| name.to_string()).collect();
    required.insert(COMPAT_RESOURCE.to_owned());
    let mut names = BTreeSet::new();
    let mut failed = false;
    for res in &report.resources {
        if !names.insert(res.name.to_ascii_lowercase()) {
            return Err(io::Error::other(format!("duplicate resource {}", res.name)));
        }
        if let Some(adapter) = alias_for_dependency(&res.name) {
            required.insert(adapter.to_owned());
            continue;
        }
        if matches!(res.outcome, ImportOutcome::Failed { .. }) {
            failed = true;
            continue;
        }
        let manifest =
            ResourceManifest::load(&res.dir.join("resource.toml")).map_err(io::Error::other)?;
        for dep in manifest.resource.dependencies {
            if dep.name.starts_with("americasm-") {
                required.insert(dep.name);
            }
        }
    }
    let mut installed = BTreeSet::new();
    while let Some(name) = required.pop_first() {
        if !installed.insert(name.clone()) {
            continue;
        }
        if names.contains(&name.to_ascii_lowercase()) {
            return Err(io::Error::other(format!(
                "source conflicts with trusted adapter {name}"
            )));
        }
        let from = adapters.join(&name);
        let target = resources.join(&name);
        copy_tree(&from, &target)
            .map_err(|e| io::Error::other(format!("copy adapter {name}: {e}")))?;
        let manifest =
            ResourceManifest::load(&target.join("resource.toml")).map_err(io::Error::other)?;
        for dep in manifest.resource.dependencies {
            required.insert(dep.name);
        }
    }
    let known =
        probe_known_globals(Some(&resources.join(COMPAT_RESOURCE))).map_err(io::Error::other)?;
    let mut rows = Vec::new();
    for res in report.resources {
        let mut notes = Vec::new();
        let mut missing = Vec::new();
        let status = if let Some(adapter) = alias_for_dependency(&res.name) {
            notes.push(format!(
                "Adapter: {adapter}. Original resource not executed."
            ));
            // A category ensure must not also start the replaced implementation.
            let archive = out.join("replaced");
            fs::create_dir_all(&archive)?;
            fs::rename(&res.dir, archive.join(&res.name))?;
            "partly"
        } else if matches!(res.outcome, ImportOutcome::Failed { .. }) {
            notes.push(
                "Manifest conversion failed. Check this resource before starting.".to_owned(),
            );
            "missing"
        } else {
            let analysis = analyse_resource(&res.dir, &known);
            if let ImportOutcome::Converted { notes: conversion } = res.outcome {
                notes.extend(conversion);
            }
            if analysis.error.is_some() || !analysis.unreadable.is_empty() || analysis.called == 0 {
                notes.push("Incomplete Lua coverage or no calls detected.".to_owned());
            }
            if analysis.raw != 0 {
                notes.push(format!(
                    "{} raw native bindings need verification.",
                    analysis.raw
                ));
            }
            missing.extend(
                analysis
                    .missing
                    .into_iter()
                    .filter(|call| !call.raw)
                    .map(|call| call.name),
            );
            if !missing.is_empty() {
                "missing"
            } else if notes.is_empty() {
                "works"
            } else {
                "partly"
            }
        };
        rows.push(
            serde_json::json!({"name":res.name,"status":status,"missing":missing,"notes":notes}),
        );
    }
    let json = serde_json::json!({"version":1,"resources":rows,"skipped_cfg_lines":cfg.skipped,"database_imported":sql.is_some()});
    fs::write(
        out.join("compat-report.json"),
        serde_json::to_vec_pretty(&json)?,
    )?;
    // Keep an imported world private until the owner deliberately chooses public endpoints.
    let defaults = "visibility private\nbind 127.0.0.1:30120\nasset_http_bind 127.0.0.1:30122\nweb_panel_bind 127.0.0.1:40120\n";
    let creator = if script_characters {
        "builtin_character_creator false\n"
    } else {
        ""
    };
    fs::write(out.join("server.cfg"), format!("{}{defaults}{creator}", cfg.text))?;
    if let Some(file) = sql {
        import_sql(file, &out.join("americasm.db")).map_err(io::Error::other)?;
    }
    if cfg.skipped > 0 {
        eprintln!(
            "Skipped {} unsupported or sensitive config lines. Review server.cfg.",
            cfg.skipped
        );
    }
    if cfg.mysql && sql.is_none() {
        eprintln!("Source uses MySQL. Supply --sql with a supported export before starting.");
        failed = true;
    }
    Ok(!failed)
}

/// Never overwrite an existing destination, and never run an executable selected by the source.
pub fn run(
    source: &Path,
    output: &Path,
    adapters: &Path,
    sql: Option<&Path>,
    script_characters: bool,
    start: Option<&Path>,
) -> io::Result<()> {
    let source = source.canonicalize()?;
    let adapters = adapters.canonicalize()?;
    let server = start.map(Path::canonicalize).transpose()?;
    if server
        .as_ref()
        .is_some_and(|p| !p.is_file() || p.starts_with(&source))
    {
        return Err(io::Error::other(
            "select an installed server outside the import source",
        ));
    }
    let name = output
        .file_name()
        .ok_or_else(|| io::Error::other("expected a new server folder"))?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let dest = parent.join(name);
    if dest.starts_with(&source)
        || dest.starts_with(&adapters)
        || adapters.starts_with(&source)
        || dest.try_exists()?
    {
        return Err(io::Error::other(
            "choose a new destination outside source and adapters, using independent trusted adapters",
        ));
    }
    let temp = parent.join(format!(".am-import-{}", std::process::id()));
    fs::create_dir(&temp)?;
    let result = stage(&source, &temp, &adapters, sql, script_characters).and_then(|ready| {
        fs::rename(&temp, &dest)?;
        Ok(ready)
    });
    let ready = match result {
        Ok(v) => v,
        Err(e) => {
            fs::remove_dir_all(&temp)?;
            return Err(e);
        }
    };
    println!(
        "Compatibility report: {}",
        dest.join("compat-report.json").display()
    );
    if let Some(exe) = server {
        if !ready {
            return Err(io::Error::other(
                "server not started. Resolve import warnings first",
            ));
        }
        let status = Command::new(exe)
            .current_dir(dest)
            .env_remove("AMERICASM_DATABASE_URL")
            .args(["--config", "server.cfg", "--non-interactive"])
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!("server exited with {status}")));
        }
    }
    Ok(())
}
