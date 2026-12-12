use crate::{
    codec::joaat::joaat_lower,
    meta,
    rsc7::{Result, decode},
    textures,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct Bounds(Option<([f32; 3], [f32; 3])>);
impl Bounds {
    fn include(&mut self, point: [f32; 3]) {
        let (lo, hi) = self.0.get_or_insert((point, point));
        for i in 0..3 {
            lo[i] = lo[i].min(point[i]);
            hi[i] = hi[i].max(point[i]);
        }
    }
    fn describe(&self) -> String {
        match self.0 {
            Some((lo, hi)) => format!("min={lo:?} max={hi:?}"),
            None => "empty".to_owned(),
        }
    }
}

#[derive(Default)]
struct Catalog {
    names: BTreeMap<u32, BTreeSet<String>>,
    assets: BTreeSet<(u32, u32)>,
    members: BTreeSet<(u32, u32)>,
    time_flags: BTreeSet<(u32, u32)>,
    definitions: BTreeMap<u32, BTreeSet<(u32, u32, u32)>>,
    refs: BTreeMap<(&'static str, u32), usize>,
    bounds: Bounds,
    envelope: Bounds,
    interior_count: usize,
    sizes: BTreeMap<String, (usize, u64)>,
    textures: BTreeMap<(String, usize, usize, u8, u32), (usize, usize)>,
}

impl Catalog {
    fn candidate(&mut self, name: &str) {
        self.names
            .entry(joaat_lower(name))
            .or_default()
            .insert(name.to_ascii_lowercase());
    }

    fn register(&mut self, ext: &str, stem: &str, size: u64) {
        self.candidate(stem);
        let counts = self.sizes.entry(ext.into()).or_default();
        counts.0 += 1;
        counts.1 += size;
        let kind = match ext {
            "yft" => 1,
            "ydr" => 2,
            "ydd" => 3,
            _ => return,
        };
        self.assets.insert((kind, joaat_lower(stem)));
    }

    fn add_map(&mut self, map: meta::Map) {
        self.time_flags.extend(map.time_flags);
        for (hash, kind, asset, dict) in map.definitions {
            self.definitions
                .entry(hash)
                .or_default()
                .insert((kind, asset, dict));
        }
        self.interior_count += map.interiors;
        for (hash, pos) in map.entities {
            self.bounds.include(pos);
            self.envelope.include(pos);
            *self.refs.entry(("entity", hash)).or_default() += 1;
        }
        for (hash, count, lo, hi) in map.grass {
            self.envelope.include(lo);
            self.envelope.include(hi);
            *self.refs.entry(("grass", hash)).or_default() += count;
        }
        for (hash, pos) in map.generators {
            self.envelope.include(pos);
            *self.refs.entry(("generator", hash)).or_default() += 1;
        }
    }

    fn add_dict(&mut self, ext: &str, stem: &str, dict: textures::Dictionaries) {
        for hash in dict.models {
            self.members.insert((joaat_lower(stem), hash));
        }
        for t in dict.textures {
            let entry = self
                .textures
                .entry((ext.into(), t.width, t.height, t.levels, t.format))
                .or_default();
            entry.0 += 1;
            entry.1 += t.size;
        }
    }

    fn missing(&self) -> String {
        let mut rows = String::from("source\thash\tname_candidates\tplacements\treason\n");
        for (&(source, hash), count) in &self.refs {
            if source == "generator" && hash == 0 {
                continue;
            }
            let reason = if let Some(defs) = self.definitions.get(&hash) {
                if defs.iter().any(|&(kind, asset, dict)| match kind {
                    4 => true, // MLO definitions contain their own child list
                    3 => self.members.contains(&(dict, asset)),
                    _ => self.assets.contains(&(kind, asset)),
                }) {
                    continue;
                }
                if defs.iter().all(|&(_, asset, _)| asset == 0)
                    && (self.assets.contains(&(1, hash)) || self.assets.contains(&(2, hash)))
                {
                    "empty_asset_name"
                } else if defs.iter().any(|&(_, asset, _)| {
                    self.assets.contains(&(1, asset)) || self.assets.contains(&(2, asset))
                }) {
                    "asset_type_mismatch"
                } else {
                    "no_local_asset"
                }
            } else if self.assets.iter().any(|&(_, key)| key == hash) {
                if source == "generator" && self.assets.contains(&(1, hash)) {
                    continue;
                }
                "asset_without_archetype"
            } else {
                "no_local_match"
            };
            let names = self
                .names
                .get(&hash)
                .map(|s| s.iter().cloned().collect::<Vec<_>>().join("|"))
                .unwrap_or_default();
            writeln!(rows, "{source}\t{hash:08x}\t{names}\t{count}\t{reason}").unwrap();
        }
        rows
    }

    fn reports(&self) -> [(&'static str, String); 5] {
        let mut files = String::from("extension\tfiles\tbytes\n");
        for (ext, (n, size)) in &self.sizes {
            writeln!(files, "{ext}\t{n}\t{size}").unwrap();
        }
        let mut textures =
            String::from("source\twidth\theight\tmips\tformat_hex\ttextures\tmip_bytes\n");
        for ((ext, w, h, m, f), (n, size)) in &self.textures {
            writeln!(textures, "{ext}\t{w}\t{h}\t{m}\t{f:08x}\t{n}\t{size}").unwrap();
        }
        let mut times = String::from("hash\ttime_flags\thours\n");
        for (hash, flags) in &self.time_flags {
            let hours = (0..24)
                .filter(|hour| flags & (1 << hour) != 0)
                .map(|hour| hour.to_string())
                .collect::<Vec<_>>()
                .join(",");
            writeln!(times, "{hash:08x}\t{flags:08x}\t{hours}").unwrap();
        }
        let count = |source: &str| {
            self.refs
                .iter()
                .filter(|((s, _), _)| *s == source)
                .map(|(_, n)| n)
                .sum::<usize>()
        };
        let summary = format!(
            "files={} bytes={}\ntextures={} mip_bytes={}\nentities={} including_mlo={} {}\ngrass_instances={} vehicle_generators={}\nenvelope_including_grass_batches_and_generators {}\n",
            self.sizes.values().map(|s| s.0).sum::<usize>(),
            self.sizes.values().map(|s| s.1).sum::<u64>(),
            self.textures.values().map(|s| s.0).sum::<usize>(),
            self.textures.values().map(|s| s.1).sum::<usize>(),
            count("entity"),
            self.interior_count,
            self.bounds.describe(),
            count("grass"),
            count("generator"),
            self.envelope.describe()
        );
        [
            ("files.tsv", files),
            ("textures.tsv", textures),
            ("missing.tsv", self.missing()),
            ("times.tsv", times),
            ("summary.txt", summary),
        ]
    }
}

fn walk(root: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for item in fs::read_dir(root)? {
        let item = item?;
        let kind = item.file_type()?;
        if kind.is_dir() {
            walk(&item.path(), files)?
        } else if kind.is_file() {
            files.push(item.path())
        } else {
            return Err(std::io::Error::other(format!(
                "unsupported link {}",
                item.path().display()
            )));
        }
    }
    Ok(())
}

fn inspect(path: &Path, catalog: &std::sync::Mutex<Catalog>) -> Result<()> {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let size = path.metadata().map_err(|e| e.to_string())?.len();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    catalog.lock().unwrap().register(&ext, &stem, size);
    let version = match ext.as_str() {
        "ymap" | "ytyp" => 2,
        "ydr" | "ydd" => 165,
        "ytd" => 13,
        "yft" => 162,
        "ypt" => 68,
        _ => return Ok(()),
    };
    if size > 256 * 1024 * 1024 {
        return Err("oversized input".into());
    }
    let resource = decode(&fs::read(path).map_err(|e| e.to_string())?, version)?;
    if version == 2 {
        let map = meta::parse(&resource, ext == "ytyp")?;
        catalog.lock().unwrap().add_map(map);
    } else {
        let dict = textures::inspect(&resource, &ext)?;
        catalog.lock().unwrap().add_dict(&ext, &stem, dict);
    }
    Ok(())
}

pub fn inventory(input: &Path, out: &Path, names: &[PathBuf]) -> std::io::Result<()> {
    use std::io::Error;
    let input = input.canonicalize()?;
    let output = std::path::absolute(out)?;
    let parent = output
        .ancestors()
        .find(|p| p.exists())
        .ok_or_else(|| Error::other("missing output volume"))?;
    if parent.canonicalize()?.starts_with(&input)
        || output
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(Error::other("output inside source or ambiguous path"));
    }
    let mut files = Vec::new();
    walk(&input, &mut files)?;
    if files.is_empty() {
        return Err(Error::other("empty resource tree"));
    }
    let mut catalog = Catalog::default();
    for list in names {
        for line in fs::read_to_string(list)?.lines() {
            let name = line.split('=').next().unwrap_or_default().trim();
            if !name.is_empty() && !name.contains('\t') {
                catalog.candidate(name);
            }
        }
    }
    let workers = std::thread::available_parallelism()?.get().min(6);
    let shared = std::sync::Mutex::new(catalog);
    let queue = std::sync::Mutex::new(files.into_iter());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();

        for _ in 0..workers {
            let queue = &queue;
            let shared = &shared;
            handles.push(scope.spawn(move || {
                loop {
                    let Some(path) = queue.lock().unwrap().next() else {
                        break;
                    };
                    if let Err(msg) = inspect(&path, shared) {
                        *queue.lock().unwrap() = Vec::new().into_iter();
                        return Err(Error::other(format!("{}: {msg}", path.display())));
                    }
                }

                Ok::<_, Error>(())
            }));
        }
        for h in handles {
            h.join()
                .map_err(|_| Error::other("inventory worker failed"))??;
        }
        Ok::<_, Error>(())
    })?;
    fs::create_dir_all(out)?;
    if out.canonicalize()?.starts_with(&input) {
        return Err(Error::other("output inside source"));
    }
    for (name, body) in shared.into_inner().unwrap().reports() {
        use std::io::Write;
        fs::File::create_new(out.join(name))?.write_all(body.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_absent_model_from_zero_asset_name_and_wrong_type() {
        let mut catalog = Catalog::default();
        catalog.register("yft", "a", 1024);
        let key = joaat_lower("a");
        catalog.refs.insert(("entity", key), 1);
        catalog
            .definitions
            .entry(key)
            .or_default()
            .insert((1, 0, 0));
        assert!(catalog.missing().contains("empty_asset_name"));
        catalog
            .definitions
            .insert(key, BTreeSet::from([(2, key, 0)]));
        assert!(catalog.missing().contains("asset_type_mismatch"));
        catalog
            .definitions
            .insert(key, BTreeSet::from([(1, key, 0)]));
        assert_eq!(catalog.missing().lines().count(), 1);
    }
}
