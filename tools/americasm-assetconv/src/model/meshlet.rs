//! RAGE9 clustered index buffer (meshlets): <= 128 unique vertices and <= 256 triangles per cluster.

use std::collections::HashMap;

use crate::model::ModelError;
use crate::rsc::{ALIGN, align_up, read_u16, read_u32};

/// Default no-cull 8-byte cluster cull signature observed in stock RAGE9 vehicle samples (`bmx_hi`).
pub const DEFAULT_CLUSTER_CULL: [u8; 8] = [0xFF, 0x17, 0x80, 0x00, 0x01, 0x08, 0x00, 0x00];

pub const MAX_CLUSTER_VERTS: usize = 128;
pub const MAX_CLUSTER_TRIS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshletCluster {
    pub vert_count: u8,
    pub tri_count: u16,
    pub ref_start: u16,
    pub tri_start: u16,
    pub cull_bytes: [u8; 8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusteredIndexBuffer {
    pub use_u16_refs: bool,
    pub has_cluster_palette: bool,
    pub clusters: Vec<MeshletCluster>,
    pub triangles: Vec<[u32; 3]>,
    pub refs: Vec<u32>,
    pub palette: Vec<u16>,
}

impl ClusteredIndexBuffer {
    /// Decode a RAGE9 clustered index buffer from the graphics segment (spec §3.4).
    pub fn decode(data: &[u8]) -> Result<Self, ModelError> {
        if data.len() < 12 {
            return Err(ModelError::Truncated("clustered index buffer header"));
        }
        let count_flags = read_u32(data, 0);
        let tri_count = read_u32(data, 4) as usize;
        let ref_count = read_u32(data, 8) as usize;

        let cluster_count = (count_flags & 0xFFFF) as usize;
        let use_u16_refs = (count_flags & (1 << 31)) != 0;
        let has_cluster_palette = (count_flags & (1 << 30)) != 0;

        let clusters_off = 12usize;
        let tris_off = clusters_off + cluster_count * 16;
        let refs_off = tris_off + tri_count * 4;
        let ref_stride = if use_u16_refs { 2 } else { 4 };
        let pal_off = refs_off + ref_count * ref_stride;
        let end_off = pal_off
            + if has_cluster_palette {
                cluster_count * 2
            } else {
                0
            };

        if end_off > data.len() {
            return Err(ModelError::Invalid(format!(
                "clustered index buffer needs {end_off} bytes, buffer has {}",
                data.len()
            )));
        }

        let mut clusters = Vec::with_capacity(cluster_count);
        for i in 0..cluster_count {
            let base = clusters_off + i * 16;
            let packed = read_u32(data, base);
            let starts = read_u32(data, base + 4);
            let mut cull = [0u8; 8];
            cull.copy_from_slice(&data[base + 8..base + 16]);
            clusters.push(MeshletCluster {
                vert_count: ((packed & 127) + 1) as u8,
                tri_count: (((packed >> 7) & 255) + 1) as u16,
                ref_start: (starts & 0xFFFF) as u16,
                tri_start: ((starts >> 16) & 0xFFFF) as u16,
                cull_bytes: cull,
            });
        }

        let mut refs = Vec::with_capacity(ref_count);
        for i in 0..ref_count {
            let v = if use_u16_refs {
                u32::from(read_u16(data, refs_off + i * 2))
            } else {
                read_u32(data, refs_off + i * 4)
            };
            refs.push(v);
        }

        let mut triangles = Vec::with_capacity(tri_count);
        let mut running_tri = 0usize;
        for (ci, cl) in clusters.iter().enumerate() {
            let t_start = cl.tri_start as usize;
            let r_start = cl.ref_start as usize;
            let t_len = cl.tri_count as usize;
            if t_start + t_len > tri_count {
                return Err(ModelError::Invalid(format!(
                    "cluster {ci} tri range {t_start}..{} exceeds tri_count {tri_count}",
                    t_start + t_len
                )));
            }
            for ti in t_start..t_start + t_len {
                let word = read_u32(data, tris_off + ti * 4);
                let l0 = (word & 0x7F) as usize;
                let l1 = ((word >> 7) & 0x7F) as usize;
                let l2 = ((word >> 14) & 0x7F) as usize;
                let g0 = *refs.get(r_start + l0).ok_or_else(|| {
                    ModelError::Invalid(format!("cluster {ci} ref index {} OOB", r_start + l0))
                })?;
                let g1 = *refs.get(r_start + l1).ok_or_else(|| {
                    ModelError::Invalid(format!("cluster {ci} ref index {} OOB", r_start + l1))
                })?;
                let g2 = *refs.get(r_start + l2).ok_or_else(|| {
                    ModelError::Invalid(format!("cluster {ci} ref index {} OOB", r_start + l2))
                })?;
                triangles.push([g0, g1, g2]);
                running_tri += 1;
            }
        }
        let _ = running_tri;

        let mut palette = Vec::new();
        if has_cluster_palette {
            palette.reserve(cluster_count);
            for i in 0..cluster_count {
                palette.push(read_u16(data, pal_off + i * 2));
            }
        }

        Ok(Self {
            use_u16_refs,
            has_cluster_palette,
            clusters,
            triangles,
            refs,
            palette,
        })
    }

    /// Build a clustered index buffer from a flat list of global triangles using greedy meshlet packing
    /// (<= 128 unique vertices and <= 256 triangles per cluster).
    pub fn build_greedy(triangles: &[[u32; 3]], include_palette: bool) -> (Self, Vec<u8>) {
        let max_vert = triangles
            .iter()
            .flat_map(|t| t.iter().copied())
            .max()
            .unwrap_or(0);
        let use_u16_refs = max_vert <= u32::from(u16::MAX);

        let mut clusters: Vec<MeshletCluster> = Vec::new();
        let mut tri_words: Vec<u32> = Vec::with_capacity(triangles.len());
        let mut all_refs: Vec<u32> = Vec::new();
        let mut palette: Vec<u16> = Vec::new();

        let mut cur_map: HashMap<u32, u8> = HashMap::with_capacity(MAX_CLUSTER_VERTS);
        let mut cur_refs: Vec<u32> = Vec::with_capacity(MAX_CLUSTER_VERTS);
        let mut cur_tris: Vec<[u8; 3]> = Vec::with_capacity(MAX_CLUSTER_TRIS);

        let flush = |clusters: &mut Vec<MeshletCluster>,
                     tri_words: &mut Vec<u32>,
                     all_refs: &mut Vec<u32>,
                     palette: &mut Vec<u16>,
                     cur_map: &mut HashMap<u32, u8>,
                     cur_refs: &mut Vec<u32>,
                     cur_tris: &mut Vec<[u8; 3]>| {
            if cur_tris.is_empty() {
                return;
            }
            let cid = clusters.len() as u32;
            let ref_start = all_refs.len() as u16;
            let tri_start = tri_words.len() as u16;
            all_refs.extend_from_slice(cur_refs);
            for &[a, b, c] in cur_tris.iter() {
                let w = u32::from(a) | (u32::from(b) << 7) | (u32::from(c) << 14) | (cid << 21);
                tri_words.push(w);
            }
            clusters.push(MeshletCluster {
                vert_count: cur_refs.len() as u8,
                tri_count: cur_tris.len() as u16,
                ref_start,
                tri_start,
                cull_bytes: DEFAULT_CLUSTER_CULL,
            });
            if include_palette {
                palette.push(0);
            }
            cur_map.clear();
            cur_refs.clear();
            cur_tris.clear();
        };

        for &tri in triangles {
            let mut new_verts = 0usize;
            for &v in &tri {
                if !cur_map.contains_key(&v) {
                    new_verts += 1;
                }
            }
            // Also deduplicate vertices within the same triangle.
            if tri[0] == tri[1] && !cur_map.contains_key(&tri[0]) {
                new_verts = new_verts.saturating_sub(1);
            }
            if (tri[2] == tri[0] || tri[2] == tri[1]) && !cur_map.contains_key(&tri[2]) {
                new_verts = new_verts.saturating_sub(1);
            }

            if cur_tris.len() >= MAX_CLUSTER_TRIS || cur_refs.len() + new_verts > MAX_CLUSTER_VERTS
            {
                flush(
                    &mut clusters,
                    &mut tri_words,
                    &mut all_refs,
                    &mut palette,
                    &mut cur_map,
                    &mut cur_refs,
                    &mut cur_tris,
                );
            }

            let mut local = [0u8; 3];
            for i in 0..3 {
                let v = tri[i];
                let l = match cur_map.get(&v) {
                    Some(&idx) => idx,
                    None => {
                        let idx = cur_refs.len() as u8;
                        cur_refs.push(v);
                        cur_map.insert(v, idx);
                        idx
                    }
                };
                local[i] = l;
            }
            cur_tris.push(local);
        }

        flush(
            &mut clusters,
            &mut tri_words,
            &mut all_refs,
            &mut palette,
            &mut cur_map,
            &mut cur_refs,
            &mut cur_tris,
        );

        let mut count_flags = (clusters.len() as u32) & 0xFFFF;
        if use_u16_refs {
            count_flags |= 1 << 31;
        }
        if include_palette {
            count_flags |= 1 << 30;
        }

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&count_flags.to_le_bytes());
        bytes.extend_from_slice(&(tri_words.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(all_refs.len() as u32).to_le_bytes());
        for cl in &clusters {
            let packed =
                (u32::from(cl.vert_count - 1) & 127) | ((u32::from(cl.tri_count - 1) & 255) << 7);
            let starts = u32::from(cl.ref_start) | (u32::from(cl.tri_start) << 16);
            bytes.extend_from_slice(&packed.to_le_bytes());
            bytes.extend_from_slice(&starts.to_le_bytes());
            bytes.extend_from_slice(&cl.cull_bytes);
        }
        for w in &tri_words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        if use_u16_refs {
            for &r in &all_refs {
                bytes.extend_from_slice(&(r as u16).to_le_bytes());
            }
        } else {
            for &r in &all_refs {
                bytes.extend_from_slice(&r.to_le_bytes());
            }
        }
        if include_palette {
            for &p in &palette {
                bytes.extend_from_slice(&p.to_le_bytes());
            }
        }
        let aligned = align_up(bytes.len(), ALIGN);
        bytes.resize(aligned, 0);

        let buf = Self {
            use_u16_refs,
            has_cluster_palette: include_palette,
            clusters,
            triangles: triangles.to_vec(),
            refs: all_refs,
            palette,
        };
        (buf, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greedy_meshlet_roundtrip_large_grid() {
        // 30x30 quad grid = 1800 triangles, 961 verts -> multiple clusters
        let mut tris = Vec::new();
        for y in 0..30u32 {
            for x in 0..30u32 {
                let i0 = y * 31 + x;
                let i1 = i0 + 1;
                let i2 = i0 + 31;
                let i3 = i2 + 1;
                tris.push([i0, i1, i2]);
                tris.push([i1, i3, i2]);
            }
        }
        let (built, raw) = ClusteredIndexBuffer::build_greedy(&tris, true);
        assert!(built.clusters.len() >= 8);
        for cl in &built.clusters {
            assert!(cl.vert_count as usize <= MAX_CLUSTER_VERTS);
            assert!(cl.tri_count as usize <= MAX_CLUSTER_TRIS);
        }
        let decoded = ClusteredIndexBuffer::decode(&raw).expect("decode meshlets");
        assert_eq!(decoded.triangles, tris);
    }
}
