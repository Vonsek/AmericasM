use std::io::{Error, Result};
use std::path::PathBuf;

const USAGE: &str = "usage: americasm-assetconv inventory INPUT OUTPUT [NAME_LIST ...]
       americasm-assetconv building NAME INPUT.ydr INPUT.ytd NEW_DIRECTORY
       americasm-assetconv bundle NAME INPUT.ydr INPUT.ytd NEW_RESOURCE_DIRECTORY [COLLISION.ybn]";

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let command = args.first().and_then(|a| a.to_str()).unwrap_or_default();
    let name = || {
        args[1]
            .to_str()
            .ok_or_else(|| Error::other("invalid asset name"))
    };
    let report = match (command, args.len()) {
        ("building", 5) => {
            americasm_assetconv::building::convert(name()?, &args[2], &args[3], &args[4])
        }
        ("bundle", 5 | 6) => americasm_assetconv::building::bundle(
            name()?,
            &args[2],
            &args[3],
            &args[4],
            args.get(5).map(PathBuf::as_path),
        ),
        ("inventory", 3..) => {
            return americasm_assetconv::inventory::inventory(&args[1], &args[2], &args[3..]);
        }
        _ => return Err(Error::other(USAGE)),
    }
    .map_err(|e| Error::other(e.to_string()))?;
    println!("{report}");
    Ok(())
}
