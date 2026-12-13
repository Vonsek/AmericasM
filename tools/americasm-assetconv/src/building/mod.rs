//! Convert a single high-detail static building. Verify all generated files before emission.
mod fragment;
mod legacy;
mod lighting;
mod pack;
mod partition;
mod shared;
use crate::codec::murmur3::rage9_asset_key;
use crate::model::{
    Aabb,
    drawable::{Drawable, write_standalone_drawable},
    ztyp::{ZtypCloneSpec, ZtypDocument, build_synthetic_ztyp},
};
use crate::rsc::header::Rsc8Container;
use crate::rsc7::decode;
use crate::texture::{ChunkCodec, TtpfPool, TtpfPoolBuilder, TtpfWriteOptions};
use legacy::Building;
pub use legacy::{StaticDrawable, StaticMaterial, UvPolicy, read_static, read_static_fragment};
pub use pack::{PackOptions, pack, pack_linked, pack_materials, pack_scene, pack_with_options};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn load(path: &Path, version: u32) -> Result<crate::rsc7::Resource> {
    let mut file = Vec::new();
    const LIMIT: u64 = 256 * 1024 * 1024;
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut file)?;
    if file.len() as u64 > LIMIT {
        return Err("oversized building input".into());
    }
    Ok(decode(&file, version)?)
}

fn pool(
    textures: &std::collections::BTreeMap<String, crate::texture::TextureInput>,
) -> Result<Vec<u8>> {
    let mut builder = TtpfPoolBuilder::new();
    for texture in textures.values() {
        builder.add_texture(texture.clone())?;
    }
    let bytes = builder.build(TtpfWriteOptions {
        codec: ChunkCodec::Raw,
        ..Default::default()
    })?;
    let parsed = TtpfPool::parse(bytes)?;
    for original in textures.values() {
        let got = parsed.decode_by_key(original.key)?;
        if got.width != original.width
            || got.height != original.height
            || got.format != original.format
            || got.mips != original.mips
        {
            return Err(format!("pool readback mismatch for key {:#x}", original.key).into());
        }
    }
    Ok(parsed.into_bytes())
}

fn max_error<const N: usize>(a: &[[f32; N]], b: &[[f32; N]]) -> Result<f32> {
    if a.len() != b.len() {
        return Err("vertex stream length changed".into());
    }
    let mut error = 0f32;
    for (x, y) in a.iter().flatten().zip(b.iter().flatten()) {
        if !y.is_finite() {
            return Err("non-finite output".into());
        }
        error = error.max((x - y).abs());
    }
    Ok(error)
}

#[derive(Default)]
struct Measurement {
    vertices: usize,
    triangles: usize,
    position: f32,
    uv: f32,
}

fn check_drawable(source: &Building, bytes: &[u8], bounds: Aabb) -> Result<Measurement> {
    let container = Rsc8Container::from_rsc8_bytes(bytes)?;
    let dr = Drawable::parse(&container.sys, container.gfx.len(), 0)?;
    if dr.bounds != bounds {
        return Err("drawable bounds changed".into());
    }
    let shaders = dr.shader_group.ok_or("no shader group")?.shaders;
    let geometries: Vec<_> = dr
        .lods
        .iter()
        .flat_map(|l| &l.models)
        .flat_map(|m| &m.geometries)
        .collect();
    if geometries.len() != source.meshes.len() {
        return Err("lost geometry".into());
    }
    let mut stats = Measurement::default();
    for (geom, mesh) in geometries.iter().zip(&source.meshes) {
        let slot = usize::from(mesh.shader_index);
        let texture = shaders
            .get(slot)
            .and_then(|s| s.textures.first())
            .and_then(Option::as_ref);
        if geom.shader_index != mesh.shader_index
            || texture.map(|t| t.asset_key) != Some(source.diffuse[slot])
        {
            return Err("material or diffuse binding changed".into());
        }
        let vertices = geom.decode_vertices(&container.gfx)?;
        if geom.decode_indices(&container.gfx)?.triangles != mesh.triangles
            || vertices.colors != mesh.vertices.colors
        {
            return Err("topology or vertex color mismatch".into());
        }
        stats.vertices += vertices.positions.len();
        stats.triangles += mesh.triangles.len();
        stats.position = stats
            .position
            .max(max_error(&mesh.vertices.positions, &vertices.positions)?);
        stats.uv = stats
            .uv
            .max(max_error(&mesh.vertices.uvs[0], &vertices.uvs[0])?);
    }
    if stats.position > 0.001 || stats.uv > 0.0001 {
        return Err(format!(
            "position or UV error too large: {}, {}",
            stats.position, stats.uv
        )
        .into());
    }
    Ok(stats)
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub fn convert(
    name: &str,
    ydr: &Path,
    ytd: &Path,
    out: &Path,
    parents: &[std::path::PathBuf],
) -> Result<String> {
    if !valid_name(name) {
        return Err(
            "use a lowercase ASCII asset stem of 1-63 letters, digits or underscores".into(),
        );
    }
    if out.try_exists()? {
        return Err("choose a new output directory".into());
    }
    let source = legacy::import(name, &load(ydr, 165)?, &load(ytd, 13)?, parents)?;
    let mut bounds = Aabb::empty();
    for mesh in &source.meshes {
        for &p in &mesh.vertices.positions {
            bounds.expand(p);
        }
    }
    let ttpf = pool(&source.textures)?;
    let zdr = write_standalone_drawable(name, &source.meshes, &source.diffuse)?
        .to_rsc8_bytes_uncompressed()?;
    let stats = check_drawable(&source, &zdr, bounds)?;
    let mut spec = ZtypCloneSpec::for_prop(name);
    spec.bounds = Some(bounds);
    let ztyp = build_synthetic_ztyp(&spec)?;
    let doc = ZtypDocument::parse_rsc8(&ztyp)?;
    let [arch] = doc.archetypes.as_slice() else {
        return Err("expected one archetype".into());
    };
    if arch.bb_min != bounds.min
        || arch.bb_max != bounds.max
        || arch.model_key != rage9_asset_key(name)
        || arch.drawable_key != arch.model_key
    {
        return Err("archetype identity or bounds mismatch".into());
    }
    fs::create_dir(out)?;
    for (ext, bytes) in [("ttpf", ttpf), ("zdr", zdr), ("ztyp", ztyp)] {
        fs::File::create_new(out.join(format!("{name}.{ext}")))?.write_all(&bytes)?;
    }
    Ok(format!(
        "meshes={} vertices={} triangles={} materials={} textures={} mips={} max_position_error={} max_uv_error={} auxiliary_samplers_unbound={} bounds={bounds:?}",
        source.meshes.len(),
        stats.vertices,
        stats.triangles,
        source.diffuse.len(),
        source.textures.len(),
        source
            .textures
            .values()
            .map(|t| t.mips.len())
            .sum::<usize>(),
        stats.position,
        stats.uv,
        source.auxiliary
    ))
}
