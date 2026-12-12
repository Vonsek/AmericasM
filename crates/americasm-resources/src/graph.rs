//! Deterministic topological dependency resolver with explicit cycle detection
//! and zero-dependency semantic version constraint verification.

use std::collections::{BTreeMap, HashMap};

use crate::ResourceError;
use crate::manifest::{ResourceManifest, Semver};

/// Deepest dependency chain accepted by [`resolve_start_order`].
const MAX_DEPENDENCY_DEPTH: usize = 256;

#[derive(Copy, Clone, Eq, PartialEq)]
enum VisitState {
    Visiting,
    Visited,
}

/// Resolves the deterministic start order for `targets` (and all transitive dependencies)
/// from `manifests`.
///
/// Dependencies always appear **before** any resource that depends on them.
/// Returns [`ResourceError::DependencyCycle`] with the exact cycle path if circular, or
/// [`ResourceError::IncompatibleDependencyVersion`] when a declared semver range is not met.
pub fn resolve_start_order(
    manifests: &BTreeMap<String, ResourceManifest>,
    targets: &[String],
) -> Result<Vec<String>, ResourceError> {
    let mut state: HashMap<String, VisitState> = HashMap::new();
    let mut stack: Vec<String> = Vec::new();
    let mut order: Vec<String> = Vec::new();

    for target in targets {
        if !manifests.contains_key(target) {
            return Err(ResourceError::MissingResource(target.clone()));
        }
        dfs(target, manifests, &mut state, &mut stack, &mut order)?;
    }
    Ok(order)
}

fn dfs(
    name: &str,
    manifests: &BTreeMap<String, ResourceManifest>,
    state: &mut HashMap<String, VisitState>,
    stack: &mut Vec<String>,
    order: &mut Vec<String>,
) -> Result<(), ResourceError> {
    if let Some(&st) = state.get(name) {
        match st {
            VisitState::Visited => return Ok(()),
            VisitState::Visiting => {
                let start = stack.iter().position(|n| n == name).unwrap_or(0);
                let mut cycle = stack[start..].to_vec();
                cycle.push(name.to_owned());
                return Err(ResourceError::DependencyCycle(cycle));
            }
        }
    }

    let manifest = manifests
        .get(name)
        .ok_or_else(|| ResourceError::MissingResource(name.to_owned()))?;

    // `dfs` recurses once per dependency level; a crafted chain must not overflow the host stack.
    if stack.len() >= MAX_DEPENDENCY_DEPTH {
        return Err(ResourceError::InvalidManifest(format!(
            "dependency chain deeper than {MAX_DEPENDENCY_DEPTH} levels at '{name}'"
        )));
    }
    state.insert(name.to_owned(), VisitState::Visiting);
    stack.push(name.to_owned());

    for dep in &manifest.resource.dependencies {
        let Some(dep_manifest) = manifests.get(&dep.name) else {
            return Err(ResourceError::MissingDependency {
                resource: name.to_owned(),
                dependency: dep.name.clone(),
            });
        };
        if let Some(req) = &dep.version_req {
            let found = Semver::parse(&dep_manifest.resource.version)?;
            if !req.matches(found) {
                return Err(ResourceError::IncompatibleDependencyVersion {
                    resource: name.to_owned(),
                    dependency: dep.name.clone(),
                    required: req.raw.clone(),
                    found: dep_manifest.resource.version.clone(),
                });
            }
        }
        dfs(&dep.name, manifests, state, stack, order)?;
    }

    stack.pop();
    state.insert(name.to_owned(), VisitState::Visited);
    order.push(name.to_owned());
    Ok(())
}
