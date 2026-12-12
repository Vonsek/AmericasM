//! Bake static instances into independently streamable local tiles. Paths and
//! coordinates are supplied by the caller so no map or server is built in.
use super::{Building, Result, check_drawable, legacy, load, pool, valid_name};
use crate::{
    model::{
        Aabb,
        drawable::{DrawableMeshInput, write_drawable_at_distance},
        geometry::compute_pos_quantisation,
        ztyp::{ZtypCloneSpec, ZtypDocument, build_synthetic_ztyp},
    },
    rsc7::Resource,
    texture::TextureInput,
    textures,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

struct Transform {
    offset: [f32; 3],
    rotation: [f32; 4],
    scale: [f32; 3],
}

fn cross([a, b, c]: [f32; 3], [x, y, z]: [f32; 3]) -> [f32; 3] {
    [b * z - c * y, c * x - a * z, a * y - b * x]
}

fn unit(v: [f32; 3]) -> [f32; 3] {
    let len = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if len == 0. { v } else { v.map(|x| x / len) }
}

impl Transform {
    fn parse(fields: &[&str]) -> Result<Self> {
        let mut v = [0.; 9];
        if fields.len() != v.len() {
            return Err("expected XYZ, rotation XYZW, scale XY and Z".into());
        }
        for (x, s) in v.iter_mut().zip(fields) {
            *x = s.parse::<f32>()?;
            if !x.is_finite() {
                return Err("non-finite transform".into());
            }
        }
        let [x, y, z, a, b, c, d, xy, height] = v;
        let length = (a * a + b * b + c * c + d * d).sqrt();
        if !(0.98..=1.02).contains(&length)
            || !(0.0001..=1000.).contains(&xy)
            || !(0.0001..=1000.).contains(&height)
        {
            return Err("invalid transform".into());
        }
        // YMAP stores the inverse of the local-to-world rotation.
        Ok(Self {
            offset: [x, y, z],
            rotation: [-a / length, -b / length, -c / length, d / length],
            scale: [xy, xy, height],
        })
    }

    fn rotate(&self, p: [f32; 3]) -> [f32; 3] {
        let [x, y, z, w] = self.rotation;
        let axis = [x, y, z];
        let first = cross(axis, p);
        let second = cross(axis, first);
        std::array::from_fn(|k| p[k] + 2. * (w * first[k] + second[k]))
    }

    fn apply(&self, mesh: &mut DrawableMeshInput) {
        let v = &mut mesh.vertices;
        for p in &mut v.positions {
            let rotated = self.rotate(std::array::from_fn(|i| p[i] * self.scale[i]));
            *p = std::array::from_fn(|i| rotated[i] + self.offset[i]);
        }
        for n in &mut v.normals {
            *n = unit(self.rotate(std::array::from_fn(|i| n[i] / self.scale[i])));
        }
        for t in &mut v.tangents {
            let dir = unit(self.rotate(std::array::from_fn(|i| t[i] * self.scale[i])));
            t[..3].copy_from_slice(&dir);
        }
        (v.pos_bias, v.pos_scale, v.thin_axis) = compute_pos_quantisation(&v.positions);
    }
}

struct Row<'a> {
    name: &'a str,
    distance: f32,
    model: &'a str,
    member: Option<u32>,
    dictionaries: &'a str,
    transform: Transform,
}

impl<'a> Row<'a> {
    fn parse(line: &'a str) -> Result<Self> {
        let fields: Vec<_> = line.split('\t').collect();
        let [name, dist, model, member, dictionaries, transform @ ..] = fields.as_slice() else {
            return Err("short placement row".into());
        };
        let distance = dist.parse::<f32>()?;
        if !valid_name(name) || !(0.1..=20000.).contains(&distance) {
            return Err("invalid tile name or draw distance".into());
        }
        let member = if *member == "-" {
            None
        } else {
            Some(member.parse::<u32>()?)
        };
        Ok(Self {
            name,
            distance,
            model,
            member,
            dictionaries,
            transform: Transform::parse(transform)?,
        })
    }
}

#[derive(Default)]
struct LastResource(Option<(PathBuf, Resource)>);
impl LastResource {
    fn get(&mut self, path: &Path, version: u32) -> Result<&Resource> {
        if self.0.as_ref().is_none_or(|(last, _)| last != path) {
            self.0 = Some((
                path.to_owned(),
                load(path, version).map_err(|e| format!("{}: {e}", path.display()))?,
            ));
        }
        Ok(&self.0.as_ref().ok_or("missing input")?.1)
    }
}

struct Catalog<'a> {
    root: &'a Path,
    pack: &'a str,
    last_model: LastResource,
    last_dict: LastResource,
    images: BTreeMap<String, TextureInput>,
    bytes_left: usize,
    uv_policy: legacy::UvPolicy,
    repaired_uvs: usize,
}

impl Catalog<'_> {
    fn append(&mut self, row: &Row<'_>, tile: &mut Building) -> Result<()> {
        let model = self.last_model.get(&self.root.join(row.model), 165)?;
        let part = legacy::read_with_policy(model, row.member, self.uv_policy)?;
        self.repaired_uvs += part.repaired_uvs;
        if tile.meshes.len() + part.meshes.len() > 4096 {
            return Err("too many tile geometries".into());
        }
        let mut needed = BTreeSet::new();
        for mesh in &part.meshes {
            needed.insert(
                part.materials[usize::from(mesh.shader_index)]
                    .diffuse
                    .clone(),
            );
        }
        let mut resolved = BTreeMap::new();
        for dict in row.dictionaries.split('|') {
            if needed.is_empty() {
                break;
            }
            let key_prefix = match (dict, row.member) {
                ("-", Some(hash)) => format!("{}/{}#{hash:08x}", self.pack, row.model),
                ("-", None) => format!("{}/{}", self.pack, row.model),
                _ => format!("{}/{dict}", self.pack),
            };
            for name in &needed {
                if let Some(tex) = self.images.get(&format!("{key_prefix}/{name}")) {
                    resolved.insert(name.clone(), tex.key);
                }
            }
            needed.retain(|name| !resolved.contains_key(name));
            if needed.is_empty() {
                break;
            }
            let mut selected = BTreeMap::new();
            let (src, sources) = match (dict, row.member) {
                ("-", Some(hash)) => (model, textures::member_textures(model, hash)?),
                ("-", None) => (model, textures::inspect(model, "ydr")?.textures),
                _ => {
                    let r = self.last_dict.get(&self.root.join(dict), 13)?;
                    (r, textures::inspect(r, "ytd")?.textures)
                }
            };
            let namespace = key_prefix;
            legacy::load_images(
                &namespace,
                src,
                sources,
                &mut selected,
                &mut self.bytes_left,
                Some(&needed),
            )?;
            for (name, tex) in selected {
                needed.remove(&name);
                resolved.insert(name.clone(), tex.key);
                self.images.insert(format!("{namespace}/{name}"), tex);
            }
        }
        if !needed.is_empty() {
            return Err(format!("missing diffuse textures {needed:?}").into());
        }
        for mut mesh in part.meshes {
            let material = &part.materials[usize::from(mesh.shader_index)];
            let key = resolved[&material.diffuse];
            let slot = tile
                .diffuse
                .iter()
                .position(|k| *k == key)
                .unwrap_or_else(|| {
                    tile.diffuse.push(key);
                    tile.auxiliary += material.auxiliary.len();
                    tile.diffuse.len() - 1
                });
            mesh.shader_index = u16::try_from(slot)?;
            row.transform.apply(&mut mesh);
            super::partition::append(mesh, &mut tile.meshes)?;
            if tile.meshes.len() > 4096 {
                return Err("too many tile geometries after partitioning".into());
            }
        }
        Ok(())
    }
}

/// Convert a local tab-separated manifest. One pool per job, one ZDR and
/// one ZTYP per distinct tile name. A failed input produces no output files.
pub fn pack(
    name: &str,
    manifest: &Path,
    out: &Path,
    uv_policy: legacy::UvPolicy,
) -> Result<String> {
    if !valid_name(name) || out.try_exists()? {
        return Err("choose a valid pack name and new output directory".into());
    }
    if fs::metadata(manifest)?.len() > 32 * 1024 * 1024 {
        return Err("manifest exceeds 32 MiB".into());
    }
    let input = fs::read_to_string(manifest)?;
    let mut groups = BTreeMap::new();
    for (i, line) in input.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let row = Row::parse(line).map_err(|e| format!("line {}: {e}", i + 1))?;
        groups
            .entry(row.name)
            .or_insert_with(Vec::new)
            .push((i + 1, row));
    }
    if groups.is_empty() {
        return Err("no placements".into());
    }
    let mut catalog = Catalog {
        uv_policy,
        repaired_uvs: 0,
        root: manifest.parent().ok_or("missing manifest path")?,
        pack: name,
        last_model: LastResource::default(),
        last_dict: LastResource::default(),
        images: BTreeMap::new(),
        bytes_left: 256 * 1024 * 1024,
    };
    let mut output = Vec::new();
    let (mut instances, mut triangles, mut unbound) = (0, 0, 0);
    let mut remaining = 512usize * 1024 * 1024;
    for (tile_name, rows) in &groups {
        let distance = rows[0].1.distance;
        let mut tile = Building {
            meshes: vec![],
            diffuse: vec![],
            textures: BTreeMap::new(),
            auxiliary: 0,
        };
        for (line, row) in rows {
            if distance != row.distance {
                return Err(format!("line {line}: conflicting draw distances").into());
            }
            catalog
                .append(row, &mut tile)
                .map_err(|e| format!("line {line}, {}: {e}", row.model))?;
            instances += 1;
        }
        let mut bounds = Aabb::empty();
        for mesh in &tile.meshes {
            for &p in &mesh.vertices.positions {
                bounds.expand(p);
            }
        }
        let zdr = write_drawable_at_distance(tile_name, &tile.meshes, &tile.diffuse, distance)?
            .to_rsc8_bytes_uncompressed()?;
        remaining = remaining
            .checked_sub(zdr.len())
            .ok_or("split tile pack into jobs below 512 MiB")?;
        let stats =
            check_drawable(&tile, &zdr, bounds).map_err(|e| format!("tile {tile_name}: {e}"))?;
        triangles += stats.triangles;
        unbound += tile.auxiliary;
        let mut spec = ZtypCloneSpec::for_prop(*tile_name);
        spec.bounds = Some(bounds);
        spec.lod_dist = Some(distance);
        let ztyp = build_synthetic_ztyp(&spec)?;
        let doc = ZtypDocument::parse_rsc8(&ztyp)?;
        let [arch] = doc.archetypes.as_slice() else {
            return Err("missing tile archetype".into());
        };
        if arch.lod_dist != distance || arch.bb_min != bounds.min || arch.bb_max != bounds.max {
            return Err("tile archetype bounds or draw distance changed".into());
        }
        output.push((format!("{tile_name}.zdr"), zdr));
        output.push((format!("{tile_name}.ztyp"), ztyp));
    }
    let ttpf = pool(&catalog.images)?;
    output.push((format!("{name}.ttpf"), ttpf));
    fs::create_dir(out)?;
    for (file, bytes) in output {
        fs::File::create_new(out.join(file))?.write_all(&bytes)?;
    }
    Ok(format!(
        "placements={instances} tiles={} triangles={triangles} textures={} auxiliary_samplers_unbound={unbound} repaired_uvs={}",
        groups.len(),
        catalog.images.len(),
        catalog.repaired_uvs
    ))
}
