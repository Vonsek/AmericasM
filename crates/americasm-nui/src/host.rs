//! Virtual host asset resolver serving `https://americasm-nui.local/<resource>/<rel_path>`
//! strictly from verified `FileKind::NuiFile` entries in [`ResourceCatalog`].

use std::fs;

use americasm_resources::{FileKind, ResourceCatalog};

use crate::NuiError;
use crate::security::{
    NUI_REFERRER_POLICY, NUI_X_CONTENT_TYPE_OPTIONS, STRICT_NUI_CSP, STRICT_SVG_NUI_CSP,
    audit_nui_asset_csp, mime_type_for_path, validate_nui_url,
};

/// Resolved response produced by [`VirtualHostMapper::resolve`] for WebView2
/// `WebResourceRequested` interception.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualAssetResponse {
    pub content_type: &'static str,
    pub csp_header: &'static str,
    pub x_content_type_options: &'static str,
    pub referrer_policy: &'static str,
    pub blake3_hex: String,
    pub body: Vec<u8>,
}

fn requires_csp_text_audit(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".html")
        || lower.ends_with(".htm")
        || lower.ends_with(".xhtml")
        || lower.ends_with(".svg")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".css")
}

/// Maps `https://americasm-nui.local/<resource>/<path>` exclusively to declared `FileKind::NuiFile`
/// entries inside running resources (never exposes Lua server/client scripts or arbitrary disk paths).
pub struct VirtualHostMapper;

impl VirtualHostMapper {
    /// Resolves `url` against `catalog`, enforcing strict virtual-host origin, `FileKind::NuiFile`
    /// allowlisting, BLAKE3 integrity verification on read, and live CSP/XSS auditing before serving.
    pub fn resolve(
        catalog: &ResourceCatalog,
        url: &str,
    ) -> Result<VirtualAssetResponse, NuiError> {
        let (resource, rel_path) = validate_nui_url(url)?;
        let bundle = catalog
            .running()
            .get(&resource)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        let entry = bundle
            .files
            .get(&rel_path)
            .filter(|f| f.kind == FileKind::NuiFile)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;

        let body = fs::read(&entry.disk_path)
            .map_err(|_| NuiError::AssetNotFound(url.to_owned()))?;
        let actual = blake3::hash(&body).to_hex().to_string();
        if actual != entry.blake3_hex {
            return Err(NuiError::IntegrityMismatch {
                path: rel_path,
                expected: entry.blake3_hex.clone(),
                actual,
            });
        }

        if requires_csp_text_audit(&rel_path) {
            let text = std::str::from_utf8(&body).map_err(|_| NuiError::CspViolation {
                file: rel_path.clone(),
                reason: "NUI markup/script/style asset must be valid UTF-8".to_owned(),
            })?;
            audit_nui_asset_csp(&rel_path, text)?;
        }

        let is_svg = rel_path.to_ascii_lowercase().ends_with(".svg");
        Ok(VirtualAssetResponse {
            content_type: mime_type_for_path(&rel_path),
            csp_header: if is_svg {
                STRICT_SVG_NUI_CSP
            } else {
                STRICT_NUI_CSP
            },
            x_content_type_options: NUI_X_CONTENT_TYPE_OPTIONS,
            referrer_policy: NUI_REFERRER_POLICY,
            blake3_hex: actual,
            body,
        })
    }
}
