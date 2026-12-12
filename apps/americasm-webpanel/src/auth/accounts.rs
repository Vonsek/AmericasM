//! Optional single-panel account file. Only token digests are serialized.
use super::{AdminAccountRecord, AdminRole, ct_eq_32, hex_encode};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

pub(super) const MAX_ACCOUNTS: usize = 64;
const MAX_BYTES: u64 = 16 * 1024;
const HEADER: &str = "americasm-panel-accounts-v1";

pub(super) fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !matches!(name, "owner" | "superadmin")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid panel account file")
}

pub(super) fn load(path: &Path, owner: &[u8; 32]) -> io::Result<Vec<AdminAccountRecord>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(invalid()),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }
    let mut text = String::new();
    File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES || !text.ends_with('\n') {
        return Err(invalid());
    }
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(invalid());
    }
    let mut rows: Vec<AdminAccountRecord> = Vec::new();
    for line in lines {
        let fields = line.split('\t').collect::<Vec<_>>();
        let [username, role, time, digest] = fields.as_slice() else {
            return Err(invalid());
        };
        if rows.len() >= MAX_ACCOUNTS
            || !valid_name(username)
            || digest.len() != 64
            || !digest.is_ascii()
        {
            return Err(invalid());
        }
        let mut token_hash = [0; 32];
        for (i, byte) in token_hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&digest[2 * i..2 * i + 2], 16).map_err(|_| invalid())?;
        }
        if ct_eq_32(owner, &token_hash)
            || rows
                .iter()
                .any(|a| a.username == *username || ct_eq_32(&token_hash, &a.token_hash))
        {
            return Err(invalid());
        }
        rows.push(AdminAccountRecord {
            username: (*username).to_owned(),
            role: AdminRole::parse_role(role).ok_or_else(invalid)?,
            created_unix_secs: time.parse().map_err(|_| invalid())?,
            token_hash,
        });
    }
    Ok(rows)
}

pub(super) fn save(path: &Path, rows: &[AdminAccountRecord]) -> io::Result<()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("account file nonce unavailable"))?;
    let temp = path.with_file_name(format!(".panel-{}.tmp", hex_encode(&nonce)));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temp)?;
    let result = (|| {
        writeln!(file, "{HEADER}")?;
        for row in rows {
            writeln!(
                file,
                "{}\t{}\t{}\t{}",
                row.username,
                row.role.as_str(),
                row.created_unix_secs,
                hex_encode(&row.token_hash)
            )?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err()
        && let Err(e) = fs::remove_file(&temp)
    {
        tracing::warn!(error = %e, "could not remove pending account file");
    }
    result
}
