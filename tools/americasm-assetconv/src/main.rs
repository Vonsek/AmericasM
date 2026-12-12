use std::io::{Error, Result};
use std::path::PathBuf;

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if args.len() < 3 || args[0].as_os_str() != "inventory" {
        return Err(Error::other(
            "usage: americasm-assetconv inventory INPUT OUTPUT [NAME_LIST ...]",
        ));
    }
    americasm_assetconv::inventory::inventory(&args[1], &args[2], &args[3..])
}
