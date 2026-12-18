//! Compiles the TypeScript scripts of a resource as it starts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use americasm_resources::{FileKind, ResourceBundle, ResourceError, TypeCheck};

use crate::{Compiler, Diagnostic, Input, Module, Output, types};

/// Limits on what one resource hands to the compiler.
const MAX_FILES: usize = 4_000;
const MAX_FILE_BYTES: u64 = 4 << 20;
const MAX_TOTAL_BYTES: u64 = 32 << 20;
/// Compiled files that nobody asked for in this long are deleted when the server starts.
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// What compiling a resource had to say.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Scripts that compiled now, and those whose Lua was still there from last time.
    pub compiled: usize,
    pub reused: usize,
    pub took: Duration,
    /// Type errors. They name the script and the line.
    pub warnings: Vec<Diagnostic>,
    /// Where imported files sit in a script's Lua: runtime errors there count from that line.
    pub modules: Vec<(String, Module)>,
}

impl Report {
    /// Lines for a console.
    pub fn lines(&self, resource: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .warnings
            .iter()
            .map(|d| format!("{resource}/{d}"))
            .collect();
        if self.compiled > 0 {
            out.push(format!(
                "{resource}: compiled {} TypeScript script(s) in {} ms, {} warning(s)",
                self.compiled,
                self.took.as_millis(),
                self.warnings.len()
            ));
            out.extend(self.modules.iter().map(|(script, m)| {
                format!(
                    "{resource}: errors in {script} from line {} on are in {} (line 1 is {})",
                    m.first_line, m.file, m.first_line
                )
            }));
        }
        out
    }
}

/// Compiles resources and keeps the Lua in a folder, so nothing compiles twice.
pub struct ResourceCompiler {
    compiler: Compiler,
    dir: PathBuf,
    reuse: bool,
}

impl ResourceCompiler {
    /// Writes the Lua to `dir`, which must stay there while the resources run. With `reuse` off,
    /// files found there are never trusted and everything compiles again.
    pub fn new(dir: impl Into<PathBuf>, reuse: bool) -> Self {
        let dir = dir.into();
        remove_old(&dir);
        Self {
            compiler: Compiler::new(),
            dir,
            reuse,
        }
    }

    /// Puts Lua in place of the bundle's `.ts` and `.tsx` scripts; a bundle without any is left
    /// as it is. `others` are the resources on this server, for the types of their exports. With
    /// `server_runs_node` the server scripts stay TypeScript, for Node.js.
    ///
    /// An error names every file and line that does not compile.
    pub fn compile(
        &self,
        bundle: &mut ResourceBundle,
        others: &BTreeMap<String, ResourceBundle>,
        server_runs_node: bool,
    ) -> Result<Report, ResourceError> {
        bundle.restore_sources();
        let mut scripts = bundle.typescript_scripts();
        let listed = scripts.clone();
        scripts.retain(|(_, kind)| !(server_runs_node && *kind == FileKind::ServerScript));
        if scripts.is_empty() {
            return Ok(Report::default());
        }
        let started = Instant::now();
        let name = bundle.name().to_owned();
        let failed = |message: String| ResourceError::Compile {
            resource: name.clone(),
            message,
        };
        let files = read_sources(&bundle.root_dir).map_err(failed)?;
        let inputs: BTreeMap<String, String> = files
            .iter()
            .map(|(rel, text)| {
                let hash = blake3::hash(text.as_bytes()).to_hex().to_string();
                (rel.clone(), hash)
            })
            .collect();
        for (rel, _) in &listed {
            if inputs.get(rel) != bundle.files.get(rel).map(|f| &f.blake3_hex) {
                return Err(failed(format!(
                    "{rel} changed on disk after it was indexed; run refresh or restart"
                )));
            }
        }

        let options = &bundle.manifest.typescript;
        let on_side = |side: FileKind| {
            listed
                .iter()
                .filter(move |(_, k)| *k == side || *k == FileKind::SharedScript)
                .map(|(rel, _)| rel.clone())
        };
        let mut report = Report::default();
        let mut errors = Vec::new();
        let mut lua = BTreeMap::new();
        for (rel, kind) in &scripts {
            let mut game: BTreeMap<String, String> = types::files_for(&bundle.manifest, *kind)
                .into_iter()
                .map(|(name, text)| (name.to_owned(), text.to_owned()))
                .collect();
            if *kind != FileKind::SharedScript {
                game.insert(
                    "exports.d.ts".to_owned(),
                    types::exports(others.values(), *kind),
                );
            }
            let input = Input {
                files: files.clone(),
                types: game,
                entry: rel.clone(),
                strict: options.strict,
                check: options.check != TypeCheck::Off,
                jsx_factory: options.jsx_factory.clone(),
                blocked: match kind {
                    FileKind::ServerScript => Vec::new(),
                    _ => bundle.manifest.scripts.server.clone(),
                },
                visible: on_side(*kind).filter(|other| other != rel).collect(),
                scope: name.clone(),
                whole_library: scripts.len() > 1,
            };
            let (path, output, reused) = self.one(&input).map_err(failed)?;
            if reused {
                report.reused += 1;
            } else {
                report.compiled += 1;
            }
            for d in output.diagnostics {
                if d.level == crate::Level::Error || options.check == TypeCheck::Error {
                    errors.push(d);
                } else if !report.warnings.contains(&d) {
                    // Two scripts may import the same file.
                    report.warnings.push(d);
                }
            }
            report
                .modules
                .extend(output.modules.into_iter().map(|m| (rel.clone(), m)));
            lua.insert(rel.clone(), path);
        }
        if !errors.is_empty() {
            let mut lines: Vec<String> = Vec::new();
            for d in errors {
                let line = d.to_string();
                if !lines.contains(&line) {
                    lines.push(line);
                }
            }
            return Err(failed(lines.join("\n")));
        }
        bundle.use_compiled(lua, inputs, server_runs_node)?;
        report.took = started.elapsed();
        Ok(report)
    }

    /// The Lua file for one script, what the compiler said, and whether both were already here.
    fn one(&self, input: &Input) -> Result<(PathBuf, Output, bool), String> {
        struct Blake3Writer<'a>(&'a mut blake3::Hasher);
        impl io::Write for Blake3Writer<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.update(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut key = blake3::Hasher::new();
        key.update(crate::compiler_fingerprint().as_bytes());
        serde_json::to_writer(Blake3Writer(&mut key), input).map_err(|e| e.to_string())?;
        let key = key.finalize().to_hex();
        let path = self.dir.join(format!("{}.lua", &key[..32]));
        let notes = self.dir.join(format!("{}.json", &key[..32]));
        if self.reuse
            && let Ok(text) = fs::read(&notes)
            && let Ok(mut output) = serde_json::from_slice::<Output>(&text)
            && let Ok(lua) = fs::read_to_string(&path)
            && blake3::hash(lua.as_bytes()).to_hex().as_str() == output.lua
        {
            output.lua = lua;
            return Ok((path, output, true));
        }
        let mut output = self.compiler.compile(input)?;
        if output.errors().next().is_none() {
            let write = |path: &Path, bytes: &[u8]| {
                write_whole(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
            };
            write(&path, output.lua.as_bytes())?;
            // The notes hold the hash of the Lua instead of the Lua.
            let hash = blake3::hash(output.lua.as_bytes()).to_hex().to_string();
            let lua = std::mem::replace(&mut output.lua, hash);
            write(&notes, &serde_json::to_vec(&output).map_err(|e| e.to_string())?)?;
            output.lua = lua;
        }
        Ok((path, output, false))
    }
}

/// Writes a file so that no reader ever sees half of it.
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, path)
}

fn remove_old(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let ours = entry
            .path()
            .extension()
            .is_some_and(|e| e == "lua" || e == "json" || e == "tmp");
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d > KEEP));
        if ours && old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Text of every `.ts`, `.tsx`, `.d.ts` and `.json` file of a resource, by its path in the
/// resource. Left out: hidden folders, `node_modules`, links, and folders below the resource with
/// a `package.json`, which are projects of their own (usually a web page's).
fn read_sources(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let fail = |e: io::Error| format!("{}: {e}", dir.display());
        for entry in fs::read_dir(&dir).map_err(fail)? {
            let entry = entry.map_err(fail)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().map_err(fail)?;
            if name.starts_with('.') || name == "node_modules" || kind.is_symlink() {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if let Ok(meta) = fs::symlink_metadata(entry.path())
                    && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                {
                    continue;
                }
            }
            let rel = format!("{prefix}{name}");
            let path = entry.path();
            if kind.is_dir() {
                if !path.join("package.json").is_file() {
                    stack.push((path, rel + "/"));
                }
                continue;
            }
            let lower = name.to_ascii_lowercase();
            // `americasm.d.ts` is a copy of the types that are built in.
            let wanted = [".ts", ".tsx", ".json"].iter().any(|e| lower.ends_with(e))
                && !matches!(lower.as_str(), "americasm.d.ts" | "package.json" | "tsconfig.json")
                && lower != "resource.toml.sig.json";
            let size = entry.metadata().map_err(fail)?.len();
            if !wanted || !seen.insert(rel.clone()) {
                continue;
            }
            if size > MAX_FILE_BYTES {
                if lower.ends_with(".json") {
                    continue;
                }
                return Err(format!("{rel} is larger than {} MB", MAX_FILE_BYTES >> 20));
            }
            total += size;
            if out.len() >= MAX_FILES || total > MAX_TOTAL_BYTES {
                return Err(format!(
                    "too much TypeScript: at most {MAX_FILES} files and {} MB",
                    MAX_TOTAL_BYTES >> 20
                ));
            }
            let bytes = fs::read(&path).map_err(|e| format!("{rel}: {e}"))?;
            match String::from_utf8(bytes) {
                Ok(text) => {
                    out.insert(rel, text);
                }
                Err(_) if lower.ends_with(".json") => {}
                Err(_) => return Err(format!("{rel} is not valid UTF-8")),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_cache_key_matches_buffered_json_hash() {
        struct Blake3Writer<'a>(&'a mut blake3::Hasher);
        impl io::Write for Blake3Writer<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.update(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut files = BTreeMap::new();
        files.insert("main.ts".to_owned(), "export const x: number = 1;\n".to_owned());
        files.insert("helper.ts".to_owned(), "export function f(a: string) { return a; }\n".to_owned());
        let input = Input {
            files,
            types: BTreeMap::new(),
            entry: "main.ts".to_owned(),
            strict: true,
            check: false,
            jsx_factory: "h".to_owned(),
            blocked: vec![],
            visible: vec![],
            scope: "res".to_owned(),
            whole_library: false,
        };
        let fp = crate::compiler_fingerprint();
        let mut stream = blake3::Hasher::new();
        stream.update(fp.as_bytes());
        serde_json::to_writer(Blake3Writer(&mut stream), &input).unwrap();
        let mut buf = blake3::Hasher::new();
        buf.update(fp.as_bytes());
        buf.update(&serde_json::to_vec(&input).unwrap());
        assert_eq!(stream.finalize(), buf.finalize());
    }

    #[test]
    fn read_sources_skips_linked_directories() {
        let tmp = std::env::temp_dir().join(format!(
            "americasm_ts_reparse_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let root = tmp.join("res");
        let outside = tmp.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("ok.ts"), "export const ok = 1;\n").unwrap();
        fs::write(outside.join("secret.ts"), "export const secret = 2;\n").unwrap();
        let link = root.join("ext");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        assert!(linked, "failed to create test directory link");

        let found = read_sources(&root).unwrap();
        assert!(found.contains_key("ok.ts"));
        assert!(!found.keys().any(|k| k.contains("secret")));
        let _ = fs::remove_dir_all(&tmp);
    }
}
