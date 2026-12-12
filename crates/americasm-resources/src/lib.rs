//! Modular resource manifest parser (`resource.toml`), topological dependency resolver,
//! BLAKE3 file hash index, hot-reload diffing, and strict path-traversal prevention.
//!
//! Contains **zero** unsafe code.

#![forbid(unsafe_code)]

pub mod bundle_tree;
pub mod fxmanifest;
pub mod graph;
pub mod index;
pub mod manifest;

use thiserror::Error;

pub use fxmanifest::{
    FxConversion, FxManifest, convert_fxmanifest_dir, has_fxmanifest, import_fxmanifest_dir,
    parse_fxmanifest, render_resource_toml,
};
pub use fxmanifest::MAX_MANIFEST_BYTES as MAX_FXMANIFEST_BYTES;
pub use graph::resolve_start_order;
pub use manifest::MAX_MANIFEST_BYTES as MAX_RESOURCE_TOML_BYTES;
pub use index::{FileKind, IndexedFile, ManifestDiff, ResourceBundle, ResourceCatalog};
pub use manifest::{
    CURRENT_API_VERSION, CapabilitiesManifest, DEFAULT_API_VERSION, DependencySpec,
    ExportSignatureDoc, ExportsManifest, ImportsManifest, NuiLayer, NuiManifest,
    ResourceCapability, ResourceManifest, ResourceMeta, ScriptsManifest, Semver, SemverComparator,
    SemverOp, SemverReq, StreamManifest, parse_import_spec, parse_resource_toml,
    resolve_confined_path, validate_relative_path, validate_resource_name,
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
    #[error(
        "resource '{resource}' requires '{dependency} {required}', but found version '{found}'"
    )]
    IncompatibleDependencyVersion {
        resource: String,
        dependency: String,
        required: String,
        found: String,
    },
    #[error("dependency cycle detected: {}", .0.join(" -> "))]
    DependencyCycle(Vec<String>),
    #[error("invalid import '{import}' in resource '{resource}': {reason}")]
    InvalidImport {
        resource: String,
        import: String,
        reason: String,
    },
}
