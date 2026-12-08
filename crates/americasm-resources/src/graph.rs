//! Deterministic topological dependency resolver with explicit cycle detection.

use std::collections::{BTreeMap, HashMap};

use crate::ResourceError;
use crate::manifest::ResourceManifest;

#[derive(Copy, Clone, Eq, PartialEq)]
enum VisitState {
    Visiting,
    Visited,
}

/// Resolves the deterministic start order for `targets` (and all transitive dependencies)
/// from `manifests`.
///
/// Dependencies always appear **before** any resource that depends on them.
/// Returns [`ResourceError::DependencyCycle`] with the exact cycle path if circular.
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

    state.insert(name.to_owned(), VisitState::Visiting);
    stack.push(name.to_owned());

    for dep in &manifest.resource.dependencies {
        if !manifests.contains_key(dep) {
            return Err(ResourceError::MissingDependency {
                resource: name.to_owned(),
                dependency: dep.clone(),
            });
        }
        dfs(dep, manifests, state, stack, order)?;
    }

    stack.pop();
    state.insert(name.to_owned(), VisitState::Visited);
    order.push(name.to_owned());
    Ok(())
}
