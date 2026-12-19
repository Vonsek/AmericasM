//! Modular resource manifest parser (`resource.toml`), topological dependency resolver,
//! BLAKE3 file hash index, hot-reload diffing, and strict path-traversal prevention.
//!
//! Contains **zero** unsafe code.

#![forbid(unsafe_code)]

pub mod bundle_tree;
pub mod config_schema;
pub mod conflict_detector;
pub mod file_hash_cache;
pub mod fxmanifest;
pub mod glob;
pub mod graph;
pub mod index;
pub mod locale;
pub mod manifest;
pub mod overlay;
pub mod private_cache;
pub mod typed_events;

use thiserror::Error;

pub use config_schema::{
    CONFIG_SCHEMA_FILENAME, ConfigAdminRole, ConfigApplyMode, ConfigFieldDef, ConfigFieldKind,
    ConfigSchemaError, ConfigValidationError, ConfigValue, DropdownOption, ListItemKind,
    MAX_CONFIG_SCHEMA_BYTES, MAX_SCHEMA_FIELDS, REDACTED_VALUE, ResourceConfigSchema,
    TextPatternRule, parse_config_schema_toml, validate_field_key,
};

pub use conflict_detector::{
    CONFLICT_REPORT_SCHEMA_VERSION, ConflictDetectorConfig, ConflictDiagnostic, ConflictExitCode,
    ConflictKind, ConflictOwner, ConflictReport, ConflictSeverity, ConflictSide,
    MAX_SCANNED_SCRIPT_BYTES, SharedEventSummary, detect_conflicts_in_dirs,
    detect_conflicts_in_path, detect_startup_conflicts_in_dirs,
};

pub use fxmanifest::{
    DataFileSummary, FxConversion, FxManifest, convert_fxmanifest_dir, has_fxmanifest, import_fxmanifest_dir,
    parse_data_file_summary, parse_fxmanifest, render_resource_toml,
};
pub use fxmanifest::MAX_MANIFEST_BYTES as MAX_FXMANIFEST_BYTES;
pub use graph::resolve_start_order;
pub use manifest::MAX_MANIFEST_BYTES as MAX_RESOURCE_TOML_BYTES;
pub use index::{
    CLIENT_MAX_FILE_BYTES, CLIENT_MAX_FILES_PER_RESOURCE,
    is_typescript,
    CompiledScripts, FileKind, IndexedFile, ManifestDiff, PrepareBundle, ResourceBundle,
    ResourceCatalog, is_category_dir_name,
};
pub use manifest::{
    CURRENT_API_VERSION, CapabilitiesManifest, DEFAULT_API_VERSION, DependencySpec,
    ExportSignatureDoc, ExportsManifest, FilesManifest, ImportsManifest, NuiLayer, NuiManifest,
    PlatformConstraint, ResourceCapability, ResourceManifest, ResourceMeta, ScriptsManifest, Semver,
    SemverComparator, SemverOp, SemverReq, StreamManifest, TypeCheck, TypeScriptManifest,
    parse_import_spec, parse_resource_toml, resolve_confined_path, validate_relative_path,
    validate_resource_name,
};
pub use typed_events::{
    DEFAULT_TYPED_EVENT_MAX_COLLECTION_LEN, DEFAULT_TYPED_EVENT_MAX_PAYLOAD_BYTES,
    DEFAULT_TYPED_MAP_KEY_MAX_LEN, DEFAULT_TYPED_STRING_MAX_LEN, EventDirection, EventFieldSpec,
    EventFieldType, FiniteF64, HARD_TYPED_EVENT_MAX_COLLECTION_LEN,
    HARD_TYPED_EVENT_MAX_PAYLOAD_BYTES, MAX_TYPED_ENUM_VALUES, MAX_TYPED_EVENT_FIELDS,
    MAX_TYPED_EVENT_NAME_LEN, MAX_TYPED_EVENTS_PER_RESOURCE, MAX_TYPED_FIELD_NAME_LEN,
    MAX_TYPED_SCHEMA_DEPTH, RESERVED_TYPED_EVENT_PREFIXES, TypedEventSpec, TypedEventsManifest,
    parse_type_expr, validate_field_name, validate_typed_event_name,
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
    /// A script did not compile; the message names the file and line.
    #[error("resource '{resource}' did not compile: {message}")]
    Compile { resource: String, message: String },
}
