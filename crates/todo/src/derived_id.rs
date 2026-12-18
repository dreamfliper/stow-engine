//! Ids that every device derives identically from their inputs (`docs/spec.md` SP20, SP23):
//! the first 16 bytes of a SHA-256 digest, formatted as a UUID with version 8 and variant `10` (RFC 9562
//! §5.8, custom/name-based UUIDs). A pure function of its inputs, so it does not depend on the order in
//! which changes are seen.

pub use stow_engine::derived_id::uuid8;

use super::hlc::Stamp;

/// SP20: the id of the copy made when the version `losing_version` of task `original_id` loses a conflict.
pub fn split_copy_id(original_id: &str, losing_version: Stamp) -> String {
    uuid8(format!("stow/split/v1\n{original_id}\n{losing_version}").as_bytes())
}

/// SP23: the id of the copy of checklist item `item_id` on the copy task `copy_id`.
pub fn split_item_id(copy_id: &str, item_id: &str) -> String {
    uuid8(format!("stow/split-item/v1\n{copy_id}\n{item_id}").as_bytes())
}

/// RP4 (repeats): the id of the copy of template `template` for `key` (a rule day, `first/<since>` for the
/// first copy of a `fixed` series, or an `after` series' count), `attempt` 0 unless that id was purged.
pub fn repeat_copy_id(template: &str, key: &str, attempt: u32) -> String {
    uuid8(format!("stow/repeat/v1\n{template}\n{key}\n{attempt}").as_bytes())
}

/// RP4 (repeats): the id of the copy of the template's child row `child` (a checklist item) on the copy `copy`.
pub fn repeat_child_id(copy: &str, child: &str) -> String {
    uuid8(format!("stow/repeat-child/v1\n{copy}\n{child}").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_ids_are_fixed() {
        // Expected values computed independently: `printf '<input>' | shasum -a 256`, then the version and
        // variant bits set by hand.
        //   701d4af16edbde80a871a0f77e6bbf93... -> byte 6 de -> 8e, byte 8 a8 -> a8
        //   ea60e9172c0469e9e630bcd497a08ff3... -> byte 6 69 -> 89, byte 8 e6 -> a6
        let ver = Stamp::parse("0193a1b2c3d4-0000-bbbbbbbbbbbbbbbb").unwrap();
        assert_eq!(split_copy_id("0193a1b2-0000-7000-8000-000000000001", ver), "701d4af1-6edb-8e80-a871-a0f77e6bbf93");
        assert_eq!(split_item_id("k", "i"), "ea60e917-2c04-89e9-a630-bcd497a08ff3");
        // RP4 (repeats), the same way:
        //   4f8adb15b461f3281fc6a027cb58c70d... -> byte 6 f3 -> 83, byte 8 1f -> 9f
        //   ad6c1efb045ed09ae20037949a5087c9... -> byte 6 d0 -> 80, byte 8 e2 -> a2
        //   19a412cef9e06f05d103a30b338f8635... -> byte 6 6f -> 8f, byte 8 d1 -> 91
        assert_eq!(repeat_copy_id("t1", "2026-12-07", 0), "4f8adb15-b461-8328-9fc6-a027cb58c70d");
        assert_eq!(repeat_copy_id("t1", "first/-", 0), "ad6c1efb-045e-809a-a200-37949a5087c9");
        assert_eq!(repeat_child_id("c", "i"), "19a412ce-f9e0-8f05-9103-a30b338f8635");
        assert_ne!(repeat_copy_id("t1", "2", 0), repeat_copy_id("t1", "2", 1));
    }

    #[test]
    fn version_and_variant_bits() {
        for input in ["", "a", "tag/v1\nt\nv", "中文"] {
            let id = uuid8(input.as_bytes());
            assert_eq!(id.len(), 36);
            assert_eq!(&id[14..15], "8", "{id}");
            assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"), "{id}");
            assert_eq!(id, id.to_lowercase());
        }
        assert_ne!(split_copy_id("t", Stamp::parse("000000000001-0000-0000000000000001").unwrap()), split_copy_id("t", Stamp::parse("000000000001-0000-0000000000000002").unwrap()));
    }
}
