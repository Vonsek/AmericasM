use std::io::{Error, Result};
use std::path::PathBuf;

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if (3..=4).contains(&args.len()) && args[0].as_os_str() == "bounds" {
        use americasm_assetconv::collision::{pack_bounds, pack_grouped_bounds};
        let pack = match args.get(3) {
            None => pack_bounds,
            Some(flag) if flag.as_os_str() == "--group" => pack_grouped_bounds,
            Some(_) => return Err(Error::other("unknown bounds option")),
        };
        let report = pack(&args[1], &args[2]).map_err(|e| Error::other(e.to_string()))?;
        println!("{report}");
        return Ok(());
    }
    if (4..=9).contains(&args.len()) && args[0].as_os_str() == "pack" {
        use americasm_assetconv::building::{
            PackOptions, UvPolicy, pack_linked, pack_with_options,
        };
        let mut policy = UvPolicy::Strict;
        let mut stream = false;
        let mut merge = false;
        let mut distant_textures = false;
        let mut shared = None;
        let mut flags = args[4..].iter();
        while let Some(flag) = flags.next() {
            match flag.to_str() {
                Some("--repair-uv") if policy == UvPolicy::Strict => policy = UvPolicy::Repair,
                Some("--stream-materials") if !stream => stream = true,
                Some("--shared-materials") if shared.is_none() => {
                    shared = Some(
                        flags
                            .next()
                            .ok_or_else(|| Error::other("expected material catalog"))?,
                    );
                }
                Some("--merge-static") if !merge => merge = true,
                Some("--distant-textures") if !distant_textures => distant_textures = true,
                _ => return Err(Error::other("unknown or duplicate pack option")),
            }
        }
        let name = args[1]
            .to_str()
            .ok_or_else(|| Error::other("invalid pack name"))?;
        let options = PackOptions {
            uv_policy: policy,
            stream_materials: stream,
            merge_static: merge,
            distant_textures,
        };
        let report = match shared {
            Some(table) => pack_linked(name, &args[2], &args[3], options, table),
            None => pack_with_options(name, &args[2], &args[3], options),
        }
        .map_err(|e| Error::other(e.to_string()))?;
        println!("{report}");
        return Ok(());
    }
    if args.len() >= 5 && args[0].as_os_str() == "building" {
        let name = args[1]
            .to_str()
            .ok_or_else(|| Error::other("invalid asset name"))?;
        let report =
            americasm_assetconv::building::convert(name, &args[2], &args[3], &args[4], &args[5..])
                .map_err(|e| Error::other(e.to_string()))?;
        println!("{report}");
        return Ok(());
    }
    if args.len() < 3 || args[0].as_os_str() != "inventory" {
        return Err(Error::other(
            "usage: americasm-assetconv bounds MANIFEST.tsv NEW_DIRECTORY [--group]\n       americasm-assetconv pack NAME MANIFEST.tsv NEW_DIRECTORY [--repair-uv] [--stream-materials | --shared-materials KEYS.tsv] [--merge-static] [--distant-textures]\n       americasm-assetconv inventory INPUT OUTPUT [NAME_LIST ...]\n       americasm-assetconv building NAME INPUT.ydr INPUT.ytd NEW_DIRECTORY [PARENT.ytd ...]",
        ));
    }
    americasm_assetconv::inventory::inventory(&args[1], &args[2], &args[3..])
}
