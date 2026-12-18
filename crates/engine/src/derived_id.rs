//! Ids that every device derives identically from their inputs: the first 16 bytes of a SHA-256 digest, formatted
//! as a UUID with version 8 and variant `10` (RFC 9562 §5.8, custom/name-based UUIDs). A pure function of its
//! input, so it does not depend on the order in which changes are seen. A schema builds its own derived ids on it
//! (a domain-separating prefix, then the inputs).

use sha2::{Digest, Sha256};

/// `uuid8(sha256(input))`.
pub fn uuid8(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_is_the_standard_one() {
        // FIPS 180-2 test vector "abc".
        let d = Sha256::digest(b"abc");
        let hex: String = d.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // ba7816bf 8f01 cfea 4141 40de5dae2223: byte 6 = 0xcf -> 0x8f, byte 8 = 0x41 -> 0x81.
        assert_eq!(uuid8(b"abc"), "ba7816bf-8f01-8fea-8141-40de5dae2223");
    }
}
