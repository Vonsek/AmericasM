//! Minimal PostgreSQL frontend/backend protocol (v3) client, used by [`crate::pg_mirror`].
//!
//! Scope, on purpose small:
//! - Authentication: trust, SCRAM-SHA-256 (PostgreSQL 14+ default) and cleartext password.
//!   Cleartext is only accepted on a loopback connection, so a password never crosses a network
//!   in the clear. MD5 is refused (switch the role to SCRAM).
//! - Queries: the simple protocol for statements without parameters, the extended protocol with
//!   text parameters for everything else (values are never spliced into SQL text).
//! - No TLS: `sslmode=require` / `verify-ca` / `verify-full` are refused with a clear error.
//!   Run PostgreSQL on the same machine or a private network (or through an SSH tunnel).

use std::io::{self, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// Largest backend message accepted (guards against a hostile or broken server).
const MAX_BACKEND_MESSAGE: usize = 64 * 1024 * 1024;

/// One result row: column values in text form (`None` = SQL NULL).
pub type PgRow = Vec<Option<String>>;

/// Connection settings for [`PgConn::connect`].
#[derive(Clone)]
pub struct PgConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: Option<String>,
    pub ssl_mode: Option<String>,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
}

impl std::fmt::Debug for PgConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("ssl_mode", &self.ssl_mode)
            .finish()
    }
}

impl PgConfig {
    /// Builds settings from a parsed `postgres://` DSN (user and password are percent-decoded).
    pub fn from_dsn(dsn: &crate::storage_pg::StorageDsn) -> Result<Self, String> {
        let crate::storage_pg::StorageDsn::Postgres {
            host,
            port,
            database,
            username,
            password,
            ssl_mode,
            ..
        } = dsn
        else {
            return Err("database_url is not a postgres:// URL".to_owned());
        };
        Ok(Self {
            host: host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            port: *port,
            database: percent_decode(database)?,
            user: percent_decode(username.as_deref().unwrap_or("postgres"))?,
            password: password.as_deref().map(percent_decode).transpose()?,
            ssl_mode: ssl_mode.clone(),
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(15),
        })
    }
}

fn percent_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| "bad %-escape in database_url".to_owned())?;
            out.push(hex);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "database_url user/password is not UTF-8".to_owned())
}

/// A PostgreSQL error or a transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgError {
    /// SQLSTATE code when the server reported an error (empty for I/O / protocol failures).
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for PgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{} (SQLSTATE {})", self.message, self.code)
        }
    }
}

impl PgError {
    fn proto(msg: impl Into<String>) -> Self {
        Self {
            code: String::new(),
            message: msg.into(),
        }
    }
    /// `true` when the failure was the connection (retry after reconnecting), not the SQL.
    pub fn is_connection(&self) -> bool {
        self.code.is_empty() || self.code.starts_with("08") || self.code.starts_with("57P")
    }
}

impl From<io::Error> for PgError {
    fn from(e: io::Error) -> Self {
        Self::proto(format!("connection error: {e}"))
    }
}

/// One open PostgreSQL connection.
pub struct PgConn {
    stream: TcpStream,
    broken: bool,
}

impl PgConn {
    /// Connects and authenticates.
    pub fn connect(cfg: &PgConfig) -> Result<Self, PgError> {
        if let Some(mode) = cfg.ssl_mode.as_deref()
            && matches!(
                mode.to_ascii_lowercase().as_str(),
                "require" | "verify-ca" | "verify-full"
            )
        {
            return Err(PgError::proto(format!(
                "sslmode={mode} is not supported by the built-in PostgreSQL client (no TLS). Run \
                 PostgreSQL on this machine or a private network, or tunnel it, and use \
                 sslmode=disable"
            )));
        }
        let addrs: Vec<SocketAddr> = (cfg.host.as_str(), cfg.port)
            .to_socket_addrs()
            .map_err(|e| PgError::proto(format!("cannot resolve {}: {e}", cfg.host)))?
            .collect();
        let mut last_err = None;
        let mut stream = None;
        for addr in &addrs {
            match TcpStream::connect_timeout(addr, cfg.connect_timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let stream = stream.ok_or_else(|| {
            PgError::proto(format!(
                "cannot connect to PostgreSQL at {}:{}: {}",
                cfg.host,
                cfg.port,
                last_err.map_or_else(|| "no address".to_owned(), |e| e.to_string())
            ))
        })?;
        let loopback = stream.peer_addr().is_ok_and(|a| a.ip().is_loopback());
        stream.set_read_timeout(Some(cfg.io_timeout))?;
        stream.set_write_timeout(Some(cfg.io_timeout))?;
        let _ = stream.set_nodelay(true);
        let mut conn = Self {
            stream,
            broken: false,
        };

        let mut body = Vec::new();
        body.extend_from_slice(&196_608i32.to_be_bytes());
        for (k, v) in [
            ("user", cfg.user.as_str()),
            ("database", cfg.database.as_str()),
            ("application_name", "americasm-server"),
            ("client_encoding", "UTF8"),
        ] {
            put_cstr(&mut body, k)?;
            put_cstr(&mut body, v)?;
        }
        body.push(0);
        let mut msg = Vec::with_capacity(body.len() + 4);
        msg.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        msg.extend_from_slice(&body);
        conn.stream.write_all(&msg)?;

        let mut scram: Option<ScramState> = None;
        loop {
            let (tag, payload) = conn.read_message()?;
            match tag {
                b'R' => {
                    let code = be_i32(&payload, 0)?;
                    match code {
                        0 => {}
                        3 => {
                            if !loopback {
                                return Err(PgError::proto(
                                    "PostgreSQL asked for a cleartext password over the network; \
                                     refused. Use scram-sha-256 in pg_hba.conf",
                                ));
                            }
                            let pw = cfg.password.as_deref().ok_or_else(|| {
                                PgError::proto(
                                    "PostgreSQL wants a password; add it to database_url",
                                )
                            })?;
                            let mut p = Vec::new();
                            put_cstr(&mut p, pw)?;
                            conn.send(b'p', &p)?;
                        }
                        5 => {
                            return Err(PgError::proto(
                                "PostgreSQL asked for MD5 authentication, which is not supported; \
                                 set password_encryption = scram-sha-256 and reset the password",
                            ));
                        }
                        10 => {
                            let mechs = String::from_utf8_lossy(&payload[4..]).to_string();
                            if !mechs.split('\0').any(|m| m == "SCRAM-SHA-256") {
                                return Err(PgError::proto(format!(
                                    "no supported SASL mechanism (server offers {mechs:?})"
                                )));
                            }
                            let pw = cfg.password.as_deref().ok_or_else(|| {
                                PgError::proto(
                                    "PostgreSQL wants a password; add it to database_url",
                                )
                            })?;
                            let state = ScramState::new(pw)?;
                            let first = state.client_first();
                            let mut p = Vec::new();
                            put_cstr(&mut p, "SCRAM-SHA-256")?;
                            p.extend_from_slice(&(first.len() as i32).to_be_bytes());
                            p.extend_from_slice(first.as_bytes());
                            conn.send(b'p', &p)?;
                            scram = Some(state);
                        }
                        11 => {
                            let st = scram
                                .as_mut()
                                .ok_or_else(|| PgError::proto("unexpected SASL continue"))?;
                            let server_first = std::str::from_utf8(&payload[4..])
                                .map_err(|_| PgError::proto("bad SASL message"))?;
                            let final_msg = st.client_final(server_first)?;
                            conn.send(b'p', final_msg.as_bytes())?;
                        }
                        12 => {
                            let st = scram
                                .as_mut()
                                .ok_or_else(|| PgError::proto("unexpected SASL final"))?;
                            let server_final = std::str::from_utf8(&payload[4..])
                                .map_err(|_| PgError::proto("bad SASL message"))?;
                            st.verify_server_final(server_final)?;
                        }
                        other => {
                            return Err(PgError::proto(format!(
                                "unsupported PostgreSQL authentication method {other}"
                            )));
                        }
                    }
                }
                b'E' => return Err(parse_error(&payload)),
                b'Z' => {
                    if scram.as_ref().is_some_and(|s| !s.server_verified) {
                        return Err(PgError::proto("server never proved it knows the password"));
                    }
                    return Ok(conn);
                }
                _ => {} // ParameterStatus, BackendKeyData, notices
            }
        }
    }

    /// `true` after an I/O or protocol failure: drop this connection and reconnect.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Runs one or more parameterless statements (simple query protocol).
    pub fn batch(&mut self, sql: &str) -> Result<(), PgError> {
        let mut p = Vec::new();
        put_cstr(&mut p, sql)?;
        self.send(b'Q', &p)?;
        let mut err = None;
        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'E' => err = Some(parse_error(&payload)),
                b'Z' => return err.map_or(Ok(()), Err),
                _ => {}
            }
        }
    }

    /// Runs one statement with text parameters and returns its rows.
    pub fn query(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Vec<PgRow>, PgError> {
        let mut out = self.pipeline(sql, std::slice::from_ref(&params.to_vec()))?;
        Ok(out.pop().unwrap_or_default())
    }

    /// Runs the same statement once per parameter set in one round trip (one Sync).
    /// Returns the rows of each execution. Stops at the first error (wrap in BEGIN/COMMIT).
    pub fn pipeline(
        &mut self,
        sql: &str,
        param_sets: &[Vec<Option<&str>>],
    ) -> Result<Vec<Vec<PgRow>>, PgError> {
        {
            let mut w = BufWriter::with_capacity(64 * 1024, &self.stream);
            let mut parse = Vec::new();
            put_cstr(&mut parse, "")?;
            put_cstr(&mut parse, sql)?;
            parse.extend_from_slice(&0i16.to_be_bytes());
            write_msg(&mut w, b'P', &parse)?;
            for params in param_sets {
                let mut bind = Vec::new();
                put_cstr(&mut bind, "")?;
                put_cstr(&mut bind, "")?;
                bind.extend_from_slice(&0i16.to_be_bytes());
                bind.extend_from_slice(&(params.len() as i16).to_be_bytes());
                for p in params {
                    match p {
                        None => bind.extend_from_slice(&(-1i32).to_be_bytes()),
                        Some(v) => {
                            bind.extend_from_slice(&(v.len() as i32).to_be_bytes());
                            bind.extend_from_slice(v.as_bytes());
                        }
                    }
                }
                bind.extend_from_slice(&0i16.to_be_bytes());
                write_msg(&mut w, b'B', &bind)?;
                let mut exec = Vec::new();
                put_cstr(&mut exec, "")?;
                exec.extend_from_slice(&0i32.to_be_bytes());
                write_msg(&mut w, b'E', &exec)?;
            }
            write_msg(&mut w, b'S', &[])?;
            w.flush().inspect_err(|_| self.broken = true)?;
        }
        let mut results = Vec::with_capacity(param_sets.len());
        let mut rows = Vec::new();
        let mut err = None;
        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'D' => rows.push(parse_data_row(&payload)?),
                b'C' | b'I' => results.push(std::mem::take(&mut rows)),
                b'E' => err = Some(parse_error(&payload)),
                b'Z' => return err.map_or(Ok(results), Err),
                _ => {} // ParseComplete, BindComplete, NoData, notices
            }
        }
    }

    fn send(&mut self, tag: u8, payload: &[u8]) -> Result<(), PgError> {
        let mut w = BufWriter::new(&self.stream);
        write_msg(&mut w, tag, payload)?;
        w.flush().inspect_err(|_| self.broken = true)?;
        Ok(())
    }

    fn read_message(&mut self) -> Result<(u8, Vec<u8>), PgError> {
        let mut hdr = [0u8; 5];
        self.stream
            .read_exact(&mut hdr)
            .inspect_err(|_| self.broken = true)?;
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
        if len < 4 || len as usize - 4 > MAX_BACKEND_MESSAGE {
            self.broken = true;
            return Err(PgError::proto("invalid message length from PostgreSQL"));
        }
        let mut payload = vec![0u8; len as usize - 4];
        self.stream
            .read_exact(&mut payload)
            .inspect_err(|_| self.broken = true)?;
        Ok((hdr[0], payload))
    }
}

impl Drop for PgConn {
    fn drop(&mut self) {
        if !self.broken {
            let _ = self.stream.write_all(&[b'X', 0, 0, 0, 4]);
        }
    }
}

fn write_msg(w: &mut impl Write, tag: u8, payload: &[u8]) -> Result<(), PgError> {
    let len = i32::try_from(payload.len() + 4)
        .map_err(|_| PgError::proto("message too large for PostgreSQL"))?;
    w.write_all(&[tag])?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(payload)?;
    Ok(())
}

fn put_cstr(buf: &mut Vec<u8>, s: &str) -> Result<(), PgError> {
    if s.as_bytes().contains(&0) {
        return Err(PgError::proto("NUL byte in a PostgreSQL string"));
    }
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    Ok(())
}

fn be_i32(b: &[u8], at: usize) -> Result<i32, PgError> {
    b.get(at..at + 4)
        .map(|s| i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| PgError::proto("truncated PostgreSQL message"))
}

fn parse_data_row(p: &[u8]) -> Result<PgRow, PgError> {
    let n = p
        .get(0..2)
        .map(|s| i16::from_be_bytes([s[0], s[1]]))
        .ok_or_else(|| PgError::proto("truncated data row"))?;
    let mut at = 2usize;
    let mut row = Vec::with_capacity(n.max(0) as usize);
    for _ in 0..n {
        let len = be_i32(p, at)?;
        at += 4;
        if len < 0 {
            row.push(None);
        } else {
            let end = at + len as usize;
            let v = p
                .get(at..end)
                .ok_or_else(|| PgError::proto("truncated data row"))?;
            row.push(Some(String::from_utf8_lossy(v).into_owned()));
            at = end;
        }
    }
    Ok(row)
}

fn parse_error(p: &[u8]) -> PgError {
    let mut code = String::new();
    let mut message = String::new();
    for field in p.split(|&b| b == 0) {
        if let Some((&k, v)) = field.split_first() {
            match k {
                b'C' => code = String::from_utf8_lossy(v).into_owned(),
                b'M' => message = String::from_utf8_lossy(v).into_owned(),
                _ => {}
            }
        }
    }
    if code.is_empty() {
        code = "XX000".to_owned();
    }
    PgError { code, message }
}

// ---------------------------------------------------------------------------------------------
// SCRAM-SHA-256 (RFC 5802 / RFC 7677), without channel binding.
// ---------------------------------------------------------------------------------------------

struct ScramState {
    password: String,
    client_nonce: String,
    client_first_bare: String,
    server_signature: Option<[u8; 32]>,
    server_verified: bool,
}

impl ScramState {
    fn new(password: &str) -> Result<Self, PgError> {
        let mut raw = [0u8; 24];
        getrandom::fill(&mut raw).map_err(|e| PgError::proto(format!("no randomness: {e}")))?;
        let client_nonce = base64_encode(&raw);
        Ok(Self {
            password: password.to_owned(),
            client_first_bare: format!("n=,r={client_nonce}"),
            client_nonce,
            server_signature: None,
            server_verified: false,
        })
    }

    fn client_first(&self) -> String {
        format!("n,,{}", self.client_first_bare)
    }

    fn client_final(&mut self, server_first: &str) -> Result<String, PgError> {
        let mut nonce = None;
        let mut salt = None;
        let mut iters = None;
        for part in server_first.split(',') {
            if let Some(v) = part.strip_prefix("r=") {
                nonce = Some(v);
            } else if let Some(v) = part.strip_prefix("s=") {
                salt = base64_decode(v);
            } else if let Some(v) = part.strip_prefix("i=") {
                iters = v.parse::<u32>().ok();
            }
        }
        let (Some(nonce), Some(salt), Some(iters)) = (nonce, salt, iters) else {
            return Err(PgError::proto("malformed SCRAM server-first message"));
        };
        if !nonce.starts_with(&self.client_nonce) || nonce.len() <= self.client_nonce.len() {
            return Err(PgError::proto("SCRAM nonce mismatch"));
        }
        if !(1..=10_000_000).contains(&iters) {
            return Err(PgError::proto("SCRAM iteration count out of range"));
        }
        let salted = pbkdf2_sha256(self.password.as_bytes(), &salt, iters);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key: [u8; 32] = Sha256::digest(client_key).into();
        let without_proof = format!("c=biws,r={nonce}");
        let auth_message = format!("{},{server_first},{without_proof}", self.client_first_bare);
        let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut proof = [0u8; 32];
        for i in 0..32 {
            proof[i] = client_key[i] ^ client_sig[i];
        }
        let server_key = hmac_sha256(&salted, b"Server Key");
        self.server_signature = Some(hmac_sha256(&server_key, auth_message.as_bytes()));
        Ok(format!("{without_proof},p={}", base64_encode(&proof)))
    }

    fn verify_server_final(&mut self, server_final: &str) -> Result<(), PgError> {
        let expected = self
            .server_signature
            .ok_or_else(|| PgError::proto("SCRAM out of order"))?;
        let got = server_final
            .split(',')
            .find_map(|p| p.strip_prefix("v="))
            .and_then(base64_decode)
            .ok_or_else(|| PgError::proto("SCRAM server signature missing"))?;
        let mut diff = (got.len() != 32) as u8;
        for (a, b) in got.iter().zip(expected.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return Err(PgError::proto(
                "SCRAM server signature mismatch (not the real server?)",
            ));
        }
        self.server_verified = true;
        Ok(())
    }
}

/// HMAC-SHA-256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize()
        .into()
}

/// PBKDF2-HMAC-SHA-256 with a single 32-byte output block (SCRAM `Hi()`).
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut msg = salt.to_vec();
    msg.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &msg);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for i in 0..32 {
            out[i] ^= u[i];
        }
    }
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for c in s.bytes() {
        let v = B64.iter().position(|&x| x == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for n in 0..40 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&data)).unwrap(), data);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn hmac_and_pbkdf2_match_rfc_vectors() {
        // RFC 4231 test case 2.
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 7914 section 11 PBKDF2-HMAC-SHA256 vector (first 32 bytes, c = 1).
        let dk = pbkdf2_sha256(b"passwd", b"salt", 1);
        let hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc"
        );
    }

    #[test]
    fn scram_rfc7677_example() {
        let mut st = ScramState {
            password: "pencil".to_owned(),
            client_nonce: "rOprNGfwEbeRWgbNEkqO".to_owned(),
            client_first_bare: "n=user,r=rOprNGfwEbeRWgbNEkqO".to_owned(),
            server_signature: None,
            server_verified: false,
        };
        let fin = st
            .client_final(
                "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",
            )
            .unwrap();
        assert_eq!(
            fin,
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        st.verify_server_final("v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=")
            .unwrap();
        assert!(
            st.verify_server_final("v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
                .is_err()
        );
    }

    #[test]
    fn tls_modes_are_refused() {
        let cfg = PgConfig {
            host: "127.0.0.1".to_owned(),
            port: 1,
            database: "x".to_owned(),
            user: "u".to_owned(),
            password: None,
            ssl_mode: Some("require".to_owned()),
            connect_timeout: Duration::from_millis(100),
            io_timeout: Duration::from_millis(100),
        };
        let err = PgConn::connect(&cfg).err().unwrap();
        assert!(err.message.contains("sslmode"));
    }
}
