//! Idle performance budget gate (`americasm-cli test --profile --budget-ms <f64>`).
//!
//! Boots each target resource (and its dependency closure) in an isolated Server + Client
//! dual-VM harness, warms up startup coroutines, measures `N` idle ticks (default 600) using
//! interleaved dependency-baseline subtraction, computes per-resource `mean` and `p99` tick
//! cost in milliseconds, honors per-resource `[profile] idle_budget_ms` overrides in
//! `resource.toml`, and returns machine-readable JSON or a human-readable table.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use americasm_resources::{ResourceBundle, ResourceManifest, resolve_start_order};
use americasm_scripting::ScriptRuntime;

use super::DualVmState;

/// Default number of idle ticks measured per resource when `--profile` is passed without a count.
pub const DEFAULT_IDLE_TICKS: u32 = 600;

/// Default warmup ticks run before idle sampling so one-shot startup threads settle.
pub const DEFAULT_WARMUP_TICKS: u32 = 20;

/// Simulated tick step in milliseconds (matches the 20 Hz harness tick step).
pub const DEFAULT_TICK_DT_MS: u32 = 50;

/// Configuration for [`run_idle_profile_budget`].
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileBudgetConfig {
    /// Number of idle ticks to sample per resource (default [`DEFAULT_IDLE_TICKS`]).
    pub idle_ticks: u32,
    /// Number of warmup ticks before sampling begins (default [`DEFAULT_WARMUP_TICKS`]).
    pub warmup_ticks: u32,
    /// Simulated delta-time per tick in milliseconds (default [`DEFAULT_TICK_DT_MS`]).
    pub dt_ms: u32,
    /// Optional default idle mean budget in milliseconds (overridden by `[profile] idle_budget_ms`).
    pub default_budget_ms: Option<f64>,
}

impl Default for ProfileBudgetConfig {
    fn default() -> Self {
        Self {
            idle_ticks: DEFAULT_IDLE_TICKS,
            warmup_ticks: DEFAULT_WARMUP_TICKS,
            dt_ms: DEFAULT_TICK_DT_MS,
            default_budget_ms: None,
        }
    }
}

/// Per-resource `[profile]` override parsed directly from `resource.toml`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileManifestOverride {
    /// Optional per-resource idle mean budget in milliseconds (`[profile] idle_budget_ms`).
    pub idle_budget_ms: Option<f64>,
    /// Optional justification string (`[profile] reason = "..."`).
    pub reason: Option<String>,
}

/// Measured idle tick profile and budget verdict for a single resource.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceIdleProfile {
    pub resource: String,
    pub mean_ms: f64,
    pub p99_ms: f64,
    pub server_mean_ms: f64,
    pub server_p99_ms: f64,
    pub client_mean_ms: f64,
    pub client_p99_ms: f64,
    pub budget_ms: Option<f64>,
    pub budget_override: bool,
    pub override_reason: Option<String>,
    pub passed: bool,
    pub warnings: u64,
    pub memory_bytes: usize,
    pub error: Option<String>,
}

/// Aggregated report produced by [`run_idle_profile_budget`].
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileBudgetReport {
    pub ticks: u32,
    pub warmup_ticks: u32,
    pub default_budget_ms: Option<f64>,
    pub resources: Vec<ResourceIdleProfile>,
}

impl ProfileBudgetReport {
    /// Returns `true` when every profiled resource passed its budget and had no errors.
    pub fn passed(&self) -> bool {
        self.resources.iter().all(|r| r.passed)
    }

    /// Number of resources that passed.
    pub fn passed_count(&self) -> usize {
        self.resources.iter().filter(|r| r.passed).count()
    }

    /// Number of resources that failed.
    pub fn failed_count(&self) -> usize {
        self.resources.iter().filter(|r| !r.passed).count()
    }

    /// Formats a deterministic human-readable summary table (failures and heaviest resources first).
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<32} {:>10} {:>10} {:>10} {:>10} {:>12}  STATUS",
            "RESOURCE", "MEAN(ms)", "P99(ms)", "SRV(ms)", "CLI(ms)", "BUDGET(ms)"
        );
        let _ = writeln!(out, "{}", "-".repeat(102));
        for r in &self.resources {
            let budget_str = match r.budget_ms {
                Some(b) if r.budget_override => format!("{b:.4}*"),
                Some(b) => format!("{b:.4}"),
                None => "-".to_owned(),
            };
            let status = if r.passed { "PASS" } else { "FAIL" };
            let _ = writeln!(
                out,
                "{:<32} {:>10.4} {:>10.4} {:>10.4} {:>10.4} {:>12}  {}",
                r.resource,
                r.mean_ms,
                r.p99_ms,
                r.server_mean_ms,
                r.client_mean_ms,
                budget_str,
                status
            );
            if let Some(err) = &r.error {
                let _ = writeln!(out, "  error: {err}");
            }
        }
        let _ = writeln!(out, "{}", "-".repeat(102));
        let budget_summary = match self.default_budget_ms {
            Some(b) => format!("{b:.4} ms"),
            None => "none".to_owned(),
        };
        let verdict = if self.passed() { "PASS" } else { "FAIL" };
        let _ = writeln!(
            out,
            "SUMMARY: {}/{} passed, {} failed (ticks={}, default_budget={}) -> {}",
            self.passed_count(),
            self.resources.len(),
            self.failed_count(),
            self.ticks,
            budget_summary,
            verdict
        );
        out
    }

    /// Formats a machine-readable JSON representation of the report.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        let default_budget = opt_f64_json(self.default_budget_ms);
        let _ = write!(
            out,
            "{{\"passed\":{},\"ticks\":{},\"warmup_ticks\":{},\"default_budget_ms\":{},\"total\":{},\"passed_count\":{},\"failed_count\":{},\"resources\":[",
            self.passed(),
            self.ticks,
            self.warmup_ticks,
            default_budget,
            self.resources.len(),
            self.passed_count(),
            self.failed_count()
        );
        for (idx, r) in self.resources.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let status = if r.passed { "PASS" } else { "FAIL" };
            let _ = write!(
                out,
                "{{\"resource\":\"{}\",\"mean_ms\":{:.6},\"p99_ms\":{:.6},\"server_mean_ms\":{:.6},\"server_p99_ms\":{:.6},\"client_mean_ms\":{:.6},\"client_p99_ms\":{:.6},\"budget_ms\":{},\"budget_override\":{},\"override_reason\":{},\"passed\":{},\"status\":\"{}\",\"warnings\":{},\"memory_bytes\":{},\"error\":{}}}",
                json_escape(&r.resource),
                r.mean_ms,
                r.p99_ms,
                r.server_mean_ms,
                r.server_p99_ms,
                r.client_mean_ms,
                r.client_p99_ms,
                opt_f64_json(r.budget_ms),
                r.budget_override,
                opt_str_json(r.override_reason.as_deref()),
                r.passed,
                status,
                r.warnings,
                r.memory_bytes,
                opt_str_json(r.error.as_deref())
            );
        }
        out.push_str("]}");
        out
    }
}

/// Parses an optional `[profile]` table (`idle_budget_ms`, `reason`) from `resource.toml` text.
pub fn parse_profile_override_from_toml(text: &str) -> Result<ProfileManifestOverride, String> {
    let mut out = ProfileManifestOverride::default();
    let mut section = String::new();

    for (line_idx, raw) in text.trim_start_matches('\u{FEFF}').lines().enumerate() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            section = line[2..line.len() - 2].trim().to_ascii_lowercase();
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        if section != "profile" {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
            "idle_budget_ms" => {
                let cleaned = val.replace('_', "");
                let parsed = cleaned.parse::<f64>().map_err(|_| {
                    format!(
                        "line {}: invalid [profile] idle_budget_ms value '{val}' (expected non-negative number)",
                        line_idx + 1
                    )
                })?;
                if !parsed.is_finite() || parsed < 0.0 {
                    return Err(format!(
                        "line {}: [profile] idle_budget_ms must be finite and >= 0, got {val}",
                        line_idx + 1
                    ));
                }
                out.idle_budget_ms = Some(parsed);
            }
            "reason" => {
                out.reason = Some(parse_toml_string_literal(val).map_err(|e| {
                    format!("line {}: invalid [profile] reason: {e}", line_idx + 1)
                })?);
            }
            _ => {}
        }
    }

    Ok(out)
}

/// Runs the idle performance budget gate over a single resource directory or a folder of resources.
pub fn run_idle_profile_budget(
    target_path: &Path,
    extra_resources_dir: Option<&Path>,
    config: &ProfileBudgetConfig,
) -> Result<ProfileBudgetReport, String> {
    if config.idle_ticks == 0 {
        return Err("idle_ticks must be greater than 0".to_owned());
    }
    if let Some(b) = config.default_budget_ms
        && (!b.is_finite() || b < 0.0)
    {
        return Err(format!(
            "--budget-ms must be a finite non-negative number, got {b}"
        ));
    }
    if !target_path.exists() {
        return Err(format!("path does not exist: {}", target_path.display()));
    }

    let target_dirs = collect_target_resource_dirs(target_path)?;
    if target_dirs.is_empty() {
        return Err(format!(
            "no resource.toml found in {} or its immediate subdirectories",
            target_path.display()
        ));
    }

    // Discover dependency pool across target dir(s), extra_resources_dir, parent, and ./resources.
    let mut pool: BTreeMap<String, ResourceBundle> = BTreeMap::new();
    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Some(extra) = extra_resources_dir {
        search_roots.push(extra.to_path_buf());
    }
    if target_path.join("resource.toml").is_file() {
        if let Some(parent) = target_path.parent() {
            search_roots.push(parent.to_path_buf());
        }
    } else if target_path.is_dir() {
        search_roots.push(target_path.to_path_buf());
    }
    let cwd_resources = PathBuf::from("resources");
    if cwd_resources.is_dir() {
        search_roots.push(cwd_resources);
    }

    for root in search_roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir()
                && p.join("resource.toml").is_file()
                && let Ok(b) = ResourceBundle::load_from_dir(&p)
            {
                pool.entry(b.manifest.resource.name.clone()).or_insert(b);
            }
        }
    }

    let mut results = Vec::with_capacity(target_dirs.len());
    for dir in &target_dirs {
        let fallback_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_owned();

        let manifest_path = dir.join("resource.toml");
        let raw_toml = match fs::read_to_string(&manifest_path) {
            Ok(t) => t,
            Err(e) => {
                results.push(failed_entry(
                    fallback_name,
                    config.default_budget_ms,
                    false,
                    None,
                    format!("failed to read {}: {e}", manifest_path.display()),
                ));
                continue;
            }
        };

        let profile_override = match parse_profile_override_from_toml(&raw_toml) {
            Ok(ov) => ov,
            Err(e) => {
                results.push(failed_entry(
                    fallback_name,
                    config.default_budget_ms,
                    false,
                    None,
                    e,
                ));
                continue;
            }
        };

        let effective_budget = profile_override.idle_budget_ms.or(config.default_budget_ms);
        let budget_override = profile_override.idle_budget_ms.is_some();

        let target_bundle = match ResourceBundle::load_from_dir(dir) {
            Ok(b) => b,
            Err(e) => {
                results.push(failed_entry(
                    fallback_name,
                    effective_budget,
                    budget_override,
                    profile_override.reason,
                    format!("failed to load resource bundle: {e}"),
                ));
                continue;
            }
        };

        let target_name = target_bundle.manifest.resource.name.clone();
        pool.insert(target_name.clone(), target_bundle);

        match measure_single_resource(
            &target_name,
            &pool,
            config,
            effective_budget,
            budget_override,
            profile_override.reason.clone(),
        ) {
            Ok(entry) => results.push(entry),
            Err(e) => results.push(failed_entry(
                target_name,
                effective_budget,
                budget_override,
                profile_override.reason,
                e,
            )),
        }
    }

    // Sort failures first, then heaviest mean_ms descending, then name ascending for determinism.
    results.sort_by(|a, b| {
        a.passed
            .cmp(&b.passed)
            .then_with(|| b.mean_ms.total_cmp(&a.mean_ms))
            .then_with(|| a.resource.cmp(&b.resource))
    });

    Ok(ProfileBudgetReport {
        ticks: config.idle_ticks,
        warmup_ticks: config.warmup_ticks,
        default_budget_ms: config.default_budget_ms,
        resources: results,
    })
}

fn failed_entry(
    resource: String,
    budget_ms: Option<f64>,
    budget_override: bool,
    override_reason: Option<String>,
    error: String,
) -> ResourceIdleProfile {
    ResourceIdleProfile {
        resource,
        mean_ms: 0.0,
        p99_ms: 0.0,
        server_mean_ms: 0.0,
        server_p99_ms: 0.0,
        client_mean_ms: 0.0,
        client_p99_ms: 0.0,
        budget_ms,
        budget_override,
        override_reason,
        passed: false,
        warnings: 0,
        memory_bytes: 0,
        error: Some(error),
    }
}

fn measure_single_resource(
    target_name: &str,
    pool: &BTreeMap<String, ResourceBundle>,
    config: &ProfileBudgetConfig,
    effective_budget_ms: Option<f64>,
    budget_override: bool,
    override_reason: Option<String>,
) -> Result<ResourceIdleProfile, String> {
    // Compute transitive dependency closure for target_name.
    let mut closure: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![target_name.to_owned()];
    while let Some(cur) = stack.pop() {
        if !closure.insert(cur.clone()) {
            continue;
        }
        let Some(bundle) = pool.get(&cur) else {
            return Err(format!(
                "missing dependency '{cur}' required by '{target_name}' (pass --resources-dir)"
            ));
        };
        for dep in &bundle.manifest.resource.dependencies {
            stack.push(dep.name.clone());
        }
    }

    let manifests: BTreeMap<String, ResourceManifest> = closure
        .iter()
        .filter_map(|n| pool.get(n).map(|b| (n.clone(), b.manifest.clone())))
        .collect();
    let load_order = resolve_start_order(&manifests, &[target_name.to_owned()])
        .map_err(|e| format!("dependency resolution failed: {e}"))?;

    // Resolve static @<dep>/<path> imports in topological order.
    let mut loaded_bundles: BTreeMap<String, ResourceBundle> = BTreeMap::new();
    let mut ordered_bundles: Vec<ResourceBundle> = Vec::with_capacity(load_order.len());
    for name in &load_order {
        let mut bundle = pool
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing bundle '{name}'"))?;
        bundle
            .resolve_imports_from(&loaded_bundles)
            .map_err(|e| format!("failed to resolve imports for '{name}': {e}"))?;
        loaded_bundles.insert(name.clone(), bundle.clone());
        ordered_bundles.push(bundle);
    }

    let dep_bundles: Vec<&ResourceBundle> = ordered_bundles
        .iter()
        .filter(|b| b.manifest.resource.name != target_name)
        .collect();
    let all_bundles: Vec<&ResourceBundle> = ordered_bundles.iter().collect();

    // Boot baseline (dependencies only, or empty runtime) and target (dependencies + target).
    let mut base_st = boot_dual_vm(&dep_bundles)?;
    let mut target_st = boot_dual_vm(&all_bundles)?;

    // Warmup both runtimes so one-shot startup threads settle before idle sampling.
    if config.warmup_ticks > 0 {
        base_st.advance_ticks(config.warmup_ticks, config.dt_ms)?;
        target_st.advance_ticks(config.warmup_ticks, config.dt_ms)?;
    }

    let n = config.idle_ticks as usize;
    let mut delta_srv = Vec::with_capacity(n);
    let mut delta_cli = Vec::with_capacity(n);
    let mut delta_tot = Vec::with_capacity(n);

    // Interleave baseline and target ticks (alternating order) on identical tick indices `i`.
    // Paired per-tick deltas cancel fixed host overhead AND dependency periodic timers firing on
    // the same tick without rectification bias, and prevent baseline OS spikes from collapsing p99.
    for tick_idx in 0..n {
        let ((bs, bc), (ts, tc)) = if tick_idx % 2 == 0 {
            let b = timed_single_tick(&mut base_st, config.dt_ms)?;
            let t = timed_single_tick(&mut target_st, config.dt_ms)?;
            (b, t)
        } else {
            let t = timed_single_tick(&mut target_st, config.dt_ms)?;
            let b = timed_single_tick(&mut base_st, config.dt_ms)?;
            (b, t)
        };
        delta_srv.push(ts - bs);
        delta_cli.push(tc - bc);
        delta_tot.push((ts + tc) - (bs + bc));
    }

    let srv_metrics = target_st.server_rt.metrics(target_name);
    let cli_metrics = target_st.client_rt.metrics(target_name);
    let warnings = srv_metrics.as_ref().map_or(0, |m| m.warnings)
        + cli_metrics.as_ref().map_or(0, |m| m.warnings);
    let memory_bytes = srv_metrics.as_ref().map_or(0, |m| m.memory_bytes)
        + cli_metrics.as_ref().map_or(0, |m| m.memory_bytes);

    unload_dual_vm(&mut target_st);
    unload_dual_vm(&mut base_st);

    let server_mean_ms = mean_f64(&delta_srv).max(0.0) / 1000.0;
    let client_mean_ms = mean_f64(&delta_cli).max(0.0) / 1000.0;
    let mean_ms = mean_f64(&delta_tot).max(0.0) / 1000.0;

    let server_p99_ms = percentile_f64(&delta_srv, 99).max(0.0) / 1000.0;
    let client_p99_ms = percentile_f64(&delta_cli, 99).max(0.0) / 1000.0;
    let p99_ms = percentile_f64(&delta_tot, 99).max(0.0) / 1000.0;

    let passed = match effective_budget_ms {
        Some(budget) => mean_ms <= budget,
        None => true,
    };

    Ok(ResourceIdleProfile {
        resource: target_name.to_owned(),
        mean_ms,
        p99_ms,
        server_mean_ms,
        server_p99_ms,
        client_mean_ms,
        client_p99_ms,
        budget_ms: effective_budget_ms,
        budget_override,
        override_reason,
        passed,
        warnings,
        memory_bytes,
        error: None,
    })
}

fn boot_dual_vm(bundles: &[&ResourceBundle]) -> Result<DualVmState, String> {
    let mut st = DualVmState::new()?;
    for bundle in bundles {
        let res_name = bundle.manifest.resource.name.clone();
        st.server_host.register_resource_capabilities(
            &res_name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        st.client_host.register_resource_capabilities(
            &res_name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        let DualVmState {
            server_rt,
            client_rt,
            server_host,
            client_host,
            loaded_order,
            ..
        } = &mut st;
        server_rt
            .load_resource(bundle, server_host)
            .map_err(|e| format!("server load_resource('{res_name}') failed: {e}"))?;
        client_rt
            .load_resource(bundle, client_host)
            .map_err(|e| format!("client load_resource('{res_name}') failed: {e}"))?;
        loaded_order.push(res_name);
    }
    st.pump_bridges()?;
    Ok(st)
}

fn timed_single_tick(st: &mut DualVmState, dt_ms: u32) -> Result<(f64, f64), String> {
    let t0 = Instant::now();
    st.server_rt
        .tick(dt_ms, &st.server_host)
        .map_err(|e| format!("server tick failed: {e}"))?;
    let server_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    st.pump_bridges()?;

    let t1 = Instant::now();
    st.client_rt
        .tick(dt_ms, &st.client_host)
        .map_err(|e| format!("client tick failed: {e}"))?;
    let client_us = t1.elapsed().as_secs_f64() * 1_000_000.0;
    st.pump_bridges()?;
    st.ticks_executed += 1;

    for name in &st.loaded_order {
        if st.server_rt.is_quarantined(name) {
            return Err(format!(
                "server resource '{name}' was quarantined during idle profile"
            ));
        }
        if st.client_rt.is_quarantined(name) {
            return Err(format!(
                "client resource '{name}' was quarantined during idle profile"
            ));
        }
    }

    Ok((server_us, client_us))
}

fn unload_dual_vm(st: &mut DualVmState) {
    let unload_order: Vec<String> = st.loaded_order.iter().rev().cloned().collect();
    for name in &unload_order {
        let DualVmState {
            server_rt,
            client_rt,
            server_host,
            client_host,
            ..
        } = st;
        let _ = server_rt.unload_resource_with_host(name, server_host);
        let _ = client_rt.unload_resource_with_host(name, client_host);
    }
}

fn collect_target_resource_dirs(target: &Path) -> Result<Vec<PathBuf>, String> {
    if target.join("resource.toml").is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    if !target.is_dir() {
        return Err(format!("expected directory path, got {}", target.display()));
    }
    let mut dirs = Vec::new();
    for entry in
        fs::read_dir(target).map_err(|e| format!("failed to read {}: {e}", target.display()))?
    {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        if path.is_dir() && path.join("resource.toml").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn mean_f64(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.iter().sum::<f64>() / samples.len() as f64
}

fn percentile_f64(samples: &[f64], pct: usize) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let rank = (n * pct).div_ceil(100);
    sorted[rank.saturating_sub(1).min(n - 1)]
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn parse_toml_string_literal(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    if let Some(inner) = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return Err("unterminated escape sequence".to_owned()),
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    Err(format!("expected quoted string, got '{raw}'"))
}

fn opt_f64_json(val: Option<f64>) -> String {
    match val {
        Some(v) if v.is_finite() => format!("{v:?}"),
        _ => "null".to_owned(),
    }
}

fn opt_str_json(val: Option<&str>) -> String {
    match val {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".to_owned(),
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn parse_profile_override_accepts_float_reason_and_comments() {
        let toml = r#"
[resource]
name = "demo"

[profile] # override section
idle_budget_ms = 0.05 # 50 us per tick
reason = "periodic \"sweep\" # not a comment"

[scripts]
server = ["server/main.lua"]
"#;
        let parsed = parse_profile_override_from_toml(toml).expect("parse override");
        assert_eq!(parsed.idle_budget_ms, Some(0.05));
        assert_eq!(
            parsed.reason.as_deref(),
            Some("periodic \"sweep\" # not a comment")
        );
    }

    #[test]
    fn parse_profile_override_rejects_negative_or_invalid_budget() {
        assert!(
            parse_profile_override_from_toml("[profile]\nidle_budget_ms = -0.01\n").is_err()
        );
        assert!(
            parse_profile_override_from_toml("[profile]\nidle_budget_ms = \"fast\"\n").is_err()
        );
        assert!(parse_profile_override_from_toml("[profile]\nidle_budget_ms = nan\n").is_err());
    }

    #[test]
    fn percentile_nearest_rank_computes_p99() {
        let samples: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        assert_eq!(percentile_f64(&samples, 99), 99.0);
        assert_eq!(percentile_f64(&samples, 50), 50.0);
        assert_eq!(percentile_f64(&[], 99), 0.0);
    }
}
