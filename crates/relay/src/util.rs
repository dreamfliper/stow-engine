//! Small helpers: time, randomness, hashing, encodings.

use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `2026-11-16T10:00:00.000Z`, the instant format of `stow-engine`.
pub fn instant(ms: i64) -> String {
    stow_engine::instant::format_instant(ms)
}

/// Cryptographic randomness from the OS (`/dev/urandom` exists on macOS and Linux, inside containers too).
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut out)).expect("/dev/urandom is readable");
    out
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Exactly 64 lowercase hex digits.
pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 || !b.iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c)) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, ch) in b.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(ch).ok()?, 16).ok()?;
    }
    Some(out)
}

/// base64url without padding (RFC 4648 §5).
pub fn base64url(bytes: &[u8]) -> String {
    stow_engine::change::base64_encode(bytes).trim_end_matches('=').replace('+', "-").replace('/', "_")
}

/// A new bearer token: 32 random bytes, base64url (43 characters).
pub fn new_token() -> String {
    base64url(&random_bytes::<32>())
}

/// Pairing-code alphabet: 32 symbols without 0/O and 1/I, so codes read aloud or typed survive.
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// An 8-character one-time pairing code (40 bits).
pub fn new_pairing_code() -> String {
    random_bytes::<8>().iter().map(|b| CODE_ALPHABET[(b & 31) as usize] as char).collect()
}

/// Codes are compared case-insensitively, ignoring spaces and dashes.
pub fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_ascii_uppercase()
}

/// Constant-time equality for secrets of equal length.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Creates `dir` (and its parents) and makes it `0700`. The mode change is best effort: a directory owned by
/// another user (a bind mount made writable with `0777`) cannot be changed and is used as it is.
pub fn private_dir(dir: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

/// Makes sure `path` exists with mode `0600` (an empty file when missing; an existing file is chmod-ed, best
/// effort). SQLite gives its `-wal` and `-shm` files the database file's mode, and `VACUUM INTO` accepts an
/// existing empty file, so this keeps the database, its WAL and the backups private whatever the umask.
pub fn private_file(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_codes_have_the_documented_shape() {
        let t = new_token();
        assert_eq!(t.len(), 43);
        assert!(t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_ne!(t, new_token());
        let c = new_pairing_code();
        assert_eq!(c.len(), 8);
        assert!(c.bytes().all(|b| CODE_ALPHABET.contains(&b)));
        assert_eq!(normalize_code(" abcd-efgh "), "ABCDEFGH");
        assert_eq!(parse_hex32(&hex(&sha256(b"x"))), Some(sha256(b"x")));
        assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"ab", b"abc"));
    }
}
