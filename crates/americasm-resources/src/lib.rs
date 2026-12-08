//! Modular resource manifest parser (`resource.toml`), topological dependency resolver,
//! BLAKE3 file hash index, hot-reload diffing, and strict path-traversal prevention.
//!
//! Contains **zero** unsafe code.

#![forbid(unsafe_code)]

pub mod graph;
pub mod index;
pub mod manifest;

use thiserror::Error;

pub use graph::resolve_start_order;
pub use index::{FileKind, IndexedFile, ManifestDiff, ResourceBundle, ResourceCatalog};
pub use manifest::{
    NuiManifest, ResourceManifest, ResourceMeta, ScriptsManifest, StreamManifest,
    parse_resource_toml, resolve_confined_path, validate_relative_path,
};

/// Errors produced while parsing, validating, indexing, or ordering resources.
#[derive(Debug, Error)]
pub enum ResourceError {
    #[error("I/O error at '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid resource.toml manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid resource name '{0}'")]
    InvalidResourceName(String),
    #[error("unsafe resource file path rejected (path traversal / absolute): '{0}'")]
    UnsafePath(String),
    #[error("missing resource '{0}'")]
    MissingResource(String),
    #[error("resource '{resource}' depends on missing resource '{dependency}'")]
    MissingDependency {
        resource: String,
        dependency: String,
    },
    #[error("dependency cycle detected: {}", .0.join(" -> "))]
    DependencyCycle(Vec<String>),
}
