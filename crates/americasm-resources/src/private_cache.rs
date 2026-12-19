//! Resource files kept scrambled at rest in the client's resource cache.
//!
//! The cache (`<data-mp>\resource-cache\<blake3>`) holds every server's scripts and page files.
//! Kept as they arrived, anyone browsing the folder could open and copy a server's client
//! scripts. Files that the client itself reads into memory are therefore stored scrambled with a
//! key made once per install, which never leaves the machine. This is privacy at rest against
//! casual copying, not protection from someone who controls the machine: the key sits next to
//! the cache.
//!
//! A scrambled file is [`MAGIC`], then the BLAKE3 hash of the original bytes, then the original
//! bytes XORed with a BLAKE3 keystream keyed by the install key and seeded with that hash.
//! [`read`] gives back the original bytes for scrambled and plain files alike, so caches
//! written before this change keep working.
//!
//! Files the game engine or the sound player open by path (stream assets and page audio) stay
//! plain: see [`scramble_at_rest`].

use std::fs;
use std::io;
use std::path::Path;
use std::sync::RwLock;

/// First bytes of a scrambled cache file.
pub const MAGIC: &[u8; 8] = b"AMRSC\x00\x01\x00";

/// Bytes before the scrambled body: [`MAGIC`] and the hash of the original bytes.
pub const HEADER_LEN: usize = MAGIC.len() + 32;

static INSTALL_KEY: RwLock<Option<[u8; 32]>> = RwLock::new(None);

/// Sets the per-install key used to scramble and unscramble cache files.
pub fn set_install_key(key: [u8; 32]) {
    *INSTALL_KEY.write().unwrap_or_else(|e| e.into_inner()) = Some(key);
}

/// Forgets the key (tests).
pub fn clear_install_key() {
    *INSTALL_KEY.write().unwrap_or_else(|e| e.into_inner()) = None;
}

fn install_key() -> Option<[u8; 32]> {
    *INSTALL_KEY.read().unwrap_or_else(|e| e.into_inner())
}

/// Whether a key is set, so [`scramble`] can be used.
pub fn has_install_key() -> bool {
    install_key().is_some()
}

/// Whether `bytes` are a scrambled cache file.
pub fn is_scrambled(bytes: &[u8]) -> bool {
    bytes.len() >= HEADER_LEN && bytes.starts_with(MAGIC)
}

/// Whether a file at `rel_path` of a resource is kept scrambled in the cache: everything the
/// client reads into memory (scripts, the manifest, page markup, styles, images, data). Stream
/// assets and audio stay plain, because the engine and the sound player open them by path.
pub fn scramble_at_rest(rel_path: &str, stream_asset: bool) -> bool {
    if stream_asset {
        return false;
    }
    let ext = rel_path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(
        ext.as_str(),
        "ogg" | "oga" | "opus" | "wav" | "mp3" | "flac" | "m4a" | "aac" | "weba" | "webm" | "mp4"
    )
}

fn xor_keystream(key: &[u8; 32], seed: &[u8; 32], data: &mut [u8]) {
    let mut reader = blake3::Hasher::new_keyed(key).update(seed).finalize_xof();
    let mut block = [0u8; 4096];
    for chunk in data.chunks_mut(block.len()) {
        let ks = &mut block[..chunk.len()];
        reader.fill(ks);
        for (b, k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= k;
        }
    }
}

/// Scrambles `plain` with the install key. `None` without a key.
pub fn scramble(plain: &[u8]) -> Option<Vec<u8>> {
    let key = install_key()?;
    let seed = *blake3::hash(plain).as_bytes();
    let mut out = Vec::with_capacity(HEADER_LEN + plain.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&seed);
    out.extend_from_slice(plain);
    xor_keystream(&key, &seed, &mut out[HEADER_LEN..]);
    Some(out)
}

/// The original bytes of a cache file's contents: scrambled ones are unscrambled and checked
/// against the hash in their header, plain ones are returned as they are.
pub fn unscramble(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    if !is_scrambled(&bytes) {
        return Ok(bytes);
    }
    let key = install_key().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "scrambled cache file but no install key",
        )
    })?;
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&bytes[MAGIC.len()..HEADER_LEN]);
    let mut plain = bytes[HEADER_LEN..].to_vec();
    xor_keystream(&key, &seed, &mut plain);
    if *blake3::hash(&plain).as_bytes() != seed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "scrambled cache file does not match this install's key",
        ));
    }
    Ok(plain)
}

/// Reads a file and gives back its original bytes, whether it is a scrambled cache file or a
/// plain file.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    if let Some(bytes) = crate::overlay::lookup(path) {
        return bytes.map(|shared| shared.to_vec());
    }
    unscramble(fs::read(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // The key is process-wide: tests that set it run one at a time.
    static KEY_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn scrambled_bytes_hide_the_text_and_come_back_unchanged() {
        let _g = KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_install_key([7; 32]);
        let plain = b"local secret = 'client script'\nprint(secret)\n".repeat(200);
        let stored = scramble(&plain).expect("key set");
        assert!(is_scrambled(&stored));
        assert_eq!(stored.len(), HEADER_LEN + plain.len());
        assert!(
            !stored.windows(13).any(|w| w == b"client script"),
            "the text must not be readable in the stored file"
        );
        assert_eq!(unscramble(stored).unwrap(), plain);
        clear_install_key();
    }

    #[test]
    fn another_install_cannot_read_the_file_and_plain_files_pass_through() {
        let _g = KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_install_key([1; 32]);
        let stored = scramble(b"print('hi')").unwrap();
        set_install_key([2; 32]);
        assert!(unscramble(stored.clone()).is_err());
        clear_install_key();
        assert!(unscramble(stored).is_err(), "no key, no contents");
        assert_eq!(unscramble(b"plain".to_vec()).unwrap(), b"plain");
        assert!(scramble(b"x").is_none());
    }

    #[test]
    fn empty_files_round_trip() {
        let _g = KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_install_key([3; 32]);
        let stored = scramble(b"").unwrap();
        assert_eq!(stored.len(), HEADER_LEN);
        assert_eq!(unscramble(stored).unwrap(), b"");
        clear_install_key();
    }

    #[test]
    fn only_stream_assets_and_audio_stay_plain() {
        assert!(scramble_at_rest("client/main.lua", false));
        assert!(scramble_at_rest("html/index.html", false));
        assert!(scramble_at_rest("html/app.js", false));
        assert!(scramble_at_rest("html/logo.png", false));
        assert!(scramble_at_rest("resource.toml", false));
        assert!(!scramble_at_rest("html/sounds/beep.OGG", false));
        assert!(!scramble_at_rest("html/music.mp3", false));
        assert!(!scramble_at_rest("stream/car.yft", true));
    }
}
