//! Hybrid logical clock and device ids (`docs/spec.md` §4.1-§4.2, rules SY10, SY20-SY24).
//!
//! A stamp is `(l, c, device)`: `l` = 48 bits of Unix milliseconds, `c` = a 16-bit logical counter, `device` =
//! 64 bits. Its text form is the fixed-width `LLLLLLLLLLLL-CCCC-DDDDDDDDDDDDDDDD` (lowercase hex), so comparing
//! two texts as byte strings gives the same order as comparing the tuples, which is what `Ord` derives here
//! (field order `l`, `c`, `device`). Nothing in this file depends on the order in which changes arrive.

use std::fmt;
use std::hash::{BuildHasher, Hasher};

/// Largest `l` (48 bits).
pub const MAX_L: u64 = (1 << 48) - 1;
/// Largest `c` (16 bits).
pub const MAX_C: u16 = 0xffff;
/// How far a remote stamp may pull the local clock ahead of physical time (SY22, 10 minutes).
pub const MAX_AHEAD_MS: u64 = 600_000;

/// 64-bit device id, written as 16 lowercase hex digits (SY10). `0000000000000000` is reserved for
/// derived writes (SY24) and is never assigned to a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(u64);

impl DeviceId {
    /// The reserved id of derived writes.
    pub const DERIVED: DeviceId = DeviceId(0);

    /// `None` for 0, which is reserved.
    pub fn new(value: u64) -> Option<DeviceId> {
        (value != 0).then_some(DeviceId(value))
    }

    pub fn value(self) -> u64 {
        self.0
    }

    pub fn is_derived(self) -> bool {
        self.0 == 0
    }

    /// Exactly 16 lowercase hex digits. The reserved id parses (it appears in derived stamps); callers that
    /// read a device's own id check `is_derived`.
    pub fn parse(s: &str) -> Option<DeviceId> {
        parse_hex(s, 16).map(DeviceId)
    }

    /// A new id from OS randomness: the standard library's only source of it, each `RandomState` being
    /// seeded from it (the same source as `UuidV7Generator`). Never the reserved id.
    pub fn random() -> DeviceId {
        loop {
            let word = std::collections::hash_map::RandomState::new().build_hasher().finish();
            if let Some(id) = DeviceId::new(word) {
                return id;
            }
        }
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// One HLC stamp. Also the version id of the value it wrote (SY25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Stamp {
    l: u64,
    c: u16,
    device: DeviceId,
}

impl Stamp {
    /// `None` when `l` does not fit 48 bits.
    pub fn new(l: u64, c: u16, device: DeviceId) -> Option<Stamp> {
        (l <= MAX_L).then_some(Stamp { l, c, device })
    }

    pub fn l(self) -> u64 {
        self.l
    }

    pub fn c(self) -> u16 {
        self.c
    }

    pub fn device(self) -> DeviceId {
        self.device
    }

    /// The 34-character form, lowercase hex only.
    pub fn parse(s: &str) -> Option<Stamp> {
        let b = s.as_bytes();
        if b.len() != 34 || b[12] != b'-' || b[17] != b'-' {
            return None;
        }
        Some(Stamp { l: parse_hex(&s[0..12], 12)?, c: parse_hex(&s[13..17], 4)? as u16, device: DeviceId(parse_hex(&s[18..34], 16)?) })
    }

    /// SY24: the stamp of a derived write made because of `self`. It sorts right after `self` and before
    /// every real stamp that is greater than `self`. `None` only at the very end of the 48-bit range.
    pub fn succ(self) -> Option<Stamp> {
        if self.c < MAX_C {
            Some(Stamp { l: self.l, c: self.c + 1, device: DeviceId::DERIVED })
        } else {
            Stamp::new(self.l + 1, 0, DeviceId::DERIVED)
        }
    }

    /// `l` as a 24-character instant (spec SP22 uses it for `updated_at`).
    pub fn instant(self) -> String {
        crate::instant::format_instant(self.l as i64)
    }
}

impl fmt::Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:012x}-{:04x}-{}", self.l, self.c, self.device)
    }
}

/// The clock can no longer advance: `l` would leave the 48-bit range (the year 10889).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockExhausted;

/// The persisted `(l, c)` of one device (SY23, `device.hlc` in the file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hlc {
    pub l: u64,
    pub c: u16,
}

impl Hlc {
    /// SY21, one local event (one committed mutation). `pt` = the physical time in ms, read once.
    /// `l' = max(l, pt)`; `c' = c + 1` when `l` did not move, else 0. A counter that would pass `0xffff`
    /// moves `l` on by one millisecond instead.
    pub fn local(&mut self, pt: u64, device: DeviceId) -> Result<Stamp, ClockExhausted> {
        let (l, c) = if pt > self.l {
            (pt, 0)
        } else if self.c < MAX_C {
            (self.l, self.c + 1)
        } else {
            (self.l + 1, 0)
        };
        let stamp = Stamp::new(l, c, device).ok_or(ClockExhausted)?;
        *self = Hlc { l, c };
        Ok(stamp)
    }

    /// SY22, receiving a remote stamp `m` (Kulkarni et al. Fig. 5).
    ///
    /// Out of bounds (paper §4.1): when `m.l > pt + 10 min` the local clock is advanced as if the remote
    /// stamp had been `(pt + 10 min, 0)`. The spec says only "advanced only to `pt + 600 000`"; taking the
    /// remote counter as 0 is this file's reading of it. Counter overflow is handled as in SY21 (the spec
    /// states that rule for local events only; receive needs it too).
    pub fn receive(&mut self, m: Stamp, pt: u64) -> Result<(), ClockExhausted> {
        let bound = pt.saturating_add(MAX_AHEAD_MS);
        let (ml, mc) = if m.l > bound { (bound, 0) } else { (m.l, m.c) };
        let l = self.l.max(ml).max(pt);
        let c: u32 = if l == self.l && l == ml {
            u32::from(self.c.max(mc)) + 1
        } else if l == self.l {
            u32::from(self.c) + 1
        } else if l == ml {
            u32::from(mc) + 1
        } else {
            0
        };
        let (l, c) = if c > u32::from(MAX_C) { (l + 1, 0) } else { (l, c as u16) };
        if l > MAX_L {
            return Err(ClockExhausted);
        }
        *self = Hlc { l, c };
        Ok(())
    }
}

/// Physical time for the clock from a 24-character instant (the injected `Clock::now()`); `None` for an
/// invalid instant or one before 1970.
pub fn physical_ms(instant: &str) -> Option<u64> {
    crate::instant::parse_instant(instant).and_then(|ms| u64::try_from(ms).ok())
}

/// Exactly `len` lowercase hex digits.
fn parse_hex(s: &str, len: usize) -> Option<u64> {
    if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    u64::from_str_radix(s, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(v: u64) -> DeviceId {
        DeviceId::new(v).unwrap()
    }

    fn st(l: u64, c: u16, d: u64) -> Stamp {
        Stamp::new(l, c, DeviceId(d)).unwrap()
    }

    #[test]
    fn text_form_round_trips_and_matches_the_spec_example() {
        let s = Stamp::parse("0193a1b2c3d4-0000-9f3e1a2b3c4d5e6f").unwrap();
        assert_eq!((s.l(), s.c(), s.device().value()), (0x0193a1b2c3d4, 0, 0x9f3e1a2b3c4d5e6f));
        assert_eq!(s.to_string(), "0193a1b2c3d4-0000-9f3e1a2b3c4d5e6f");
        assert_eq!(st(1, 2, 3).to_string(), "000000000001-0002-0000000000000003");
        assert_eq!(st(MAX_L, MAX_C, u64::MAX).to_string(), "ffffffffffff-ffff-ffffffffffffffff");
    }

    #[test]
    fn malformed_stamps_are_refused() {
        for bad in [
            "",
            "0193a1b2c3d4-0000-9f3e1a2b3c4d5e6",   // short
            "0193a1b2c3d4-0000-9f3e1a2b3c4d5e6f0", // long
            "0193A1B2C3D4-0000-9f3e1a2b3c4d5e6f",  // upper case
            "0193a1b2c3d4_0000-9f3e1a2b3c4d5e6f",  // separator
            "0193a1b2c3d4-000g-9f3e1a2b3c4d5e6f",  // not hex
            "+193a1b2c3d4-0000-9f3e1a2b3c4d5e6f",  // from_str_radix would take a sign
        ] {
            assert_eq!(Stamp::parse(bad), None, "{bad}");
        }
        assert_eq!(Stamp::new(MAX_L + 1, 0, dev(1)), None);
        assert_eq!(DeviceId::new(0), None);
        assert_eq!(DeviceId::parse("9f3e1a2b3c4d5e6f").unwrap().to_string(), "9f3e1a2b3c4d5e6f");
        assert_eq!(DeviceId::parse("9F3E1A2B3C4D5E6F"), None);
        assert!(DeviceId::parse("0000000000000000").unwrap().is_derived());
    }

    #[test]
    fn tuple_order_equals_byte_order_of_the_text() {
        // SY20: every pair of a mixed set, compared both ways.
        let stamps = [
            st(0, 0, 0),
            st(0, 0, 1),
            st(0, 1, 0),
            st(1, 0, 0),
            st(0x0193a1b2c3d4, 0, 0xaaaaaaaaaaaaaaaa),
            st(0x0193a1b2c3d4, 0, 0xbbbbbbbbbbbbbbbb),
            st(0x0193a1b2c3d4, 1, 0x0000000000000001),
            st(0x0193a1b2c3d4, 0xffff, 0),
            st(0x0193a1b2c3d5, 0, 0),
            st(MAX_L, MAX_C, u64::MAX),
        ];
        for a in stamps {
            for b in stamps {
                assert_eq!(a.cmp(&b), a.to_string().as_bytes().cmp(b.to_string().as_bytes()), "{a} vs {b}");
            }
        }
        // Equal l and c: the device id decides, and the derived device loses every tie.
        assert!(st(5, 5, 0) < st(5, 5, 1));
        assert!(st(5, 5, 0xbb) > st(5, 5, 0xaa));
    }

    #[test]
    fn local_events_follow_sy21() {
        let d = dev(0xaa);
        let mut h = Hlc::default();
        assert_eq!(h.local(1000, d).unwrap(), st(1000, 0, 0xaa)); // clock ahead of l: l = pt, c = 0
        assert_eq!(h.local(1000, d).unwrap(), st(1000, 1, 0xaa)); // same ms
        assert_eq!(h.local(900, d).unwrap(), st(1000, 2, 0xaa)); // physical clock went back
        assert_eq!(h.local(1001, d).unwrap(), st(1001, 0, 0xaa));
        assert_eq!(h, Hlc { l: 1001, c: 0 });
        // Counter overflow rolls into l.
        let mut h = Hlc { l: 7, c: MAX_C };
        assert_eq!(h.local(5, d).unwrap(), st(8, 0, 0xaa));
        assert_eq!(h.local(5, d).unwrap(), st(8, 1, 0xaa));
        // The end of the range.
        let mut h = Hlc { l: MAX_L, c: MAX_C };
        assert_eq!(h.local(0, d), Err(ClockExhausted));
        assert_eq!(h, Hlc { l: MAX_L, c: MAX_C }, "a failed event leaves the clock unchanged");
        assert_eq!(Hlc::default().local(MAX_L + 1, d), Err(ClockExhausted));
    }

    #[test]
    fn local_stamps_are_strictly_increasing_whatever_the_physical_clock() {
        let d = dev(1);
        let mut h = Hlc::default();
        let mut last: Option<Stamp> = None;
        for pt in [5u64, 5, 3, 9, 9, 9, 2, 100, 0, 100] {
            let s = h.local(pt, d).unwrap();
            assert!(last.is_none_or(|p| s > p));
            assert!(s.l() >= pt);
            last = Some(s);
        }
    }

    #[test]
    fn receive_follows_fig5() {
        // All three l equal: max(c, m.c) + 1.
        let mut h = Hlc { l: 10, c: 3 };
        h.receive(st(10, 7, 0xbb), 10).unwrap();
        assert_eq!(h, Hlc { l: 10, c: 8 });
        // Local l is the largest: c + 1.
        let mut h = Hlc { l: 20, c: 3 };
        h.receive(st(10, 7, 0xbb), 15).unwrap();
        assert_eq!(h, Hlc { l: 20, c: 4 });
        // Remote l is the largest: m.c + 1 (a clock behind catches up).
        let mut h = Hlc { l: 10, c: 3 };
        h.receive(st(30, 7, 0xbb), 15).unwrap();
        assert_eq!(h, Hlc { l: 30, c: 8 });
        // Physical time is the largest: 0.
        let mut h = Hlc { l: 10, c: 3 };
        h.receive(st(12, 7, 0xbb), 40).unwrap();
        assert_eq!(h, Hlc { l: 40, c: 0 });
        // Local and remote equal, physical time behind: as the first case.
        let mut h = Hlc { l: 50, c: 9 };
        h.receive(st(50, 2, 0xbb), 1).unwrap();
        assert_eq!(h, Hlc { l: 50, c: 10 });
    }

    #[test]
    fn receive_bounds_a_remote_far_ahead_and_handles_counter_overflow() {
        // More than 10 min ahead: the local clock moves only to pt + 10 min.
        let mut h = Hlc { l: 1_000, c: 0 };
        h.receive(st(10_000_000, 99, 0xbb), 1_000).unwrap();
        assert_eq!(h, Hlc { l: 1_000 + MAX_AHEAD_MS, c: 1 });
        // Exactly 10 min ahead is within bounds.
        let mut h = Hlc { l: 0, c: 0 };
        h.receive(st(1_000 + MAX_AHEAD_MS, 4, 0xbb), 1_000).unwrap();
        assert_eq!(h, Hlc { l: 1_000 + MAX_AHEAD_MS, c: 5 });
        // Counter overflow on receive rolls into l.
        let mut h = Hlc { l: 10, c: MAX_C };
        h.receive(st(10, 1, 0xbb), 10).unwrap();
        assert_eq!(h, Hlc { l: 11, c: 0 });
        let mut h = Hlc { l: MAX_L, c: MAX_C };
        assert_eq!(h.receive(st(MAX_L, 0, 0xbb), 0), Err(ClockExhausted));
    }

    #[test]
    fn a_local_event_after_receiving_is_greater_than_the_received_stamp_and_its_succ() {
        // SY24: a derived write made because of m (stamped succ(m)) loses to any later human edit.
        for (l, c, m) in [(0, 0, st(10, 3, 0xff)), (10, 3, st(10, 3, 0xff)), (99, 0, st(10, MAX_C, 0xff)), (0, 0, st(10, MAX_C, 0xff))] {
            let mut h = Hlc { l, c };
            h.receive(m, 5).unwrap();
            let next = h.local(5, dev(1)).unwrap();
            assert!(next > m && next > m.succ().unwrap(), "{next} after {m}");
        }
    }

    #[test]
    fn succ_sorts_right_after_its_stamp() {
        let s = st(10, 3, 0xff);
        assert_eq!(s.succ().unwrap(), st(10, 4, 0));
        assert!(s.succ().unwrap() > s);
        assert!(s.succ().unwrap() < st(10, 4, 1), "the derived device loses the tie with any real device");
        assert_eq!(st(10, MAX_C, 5).succ().unwrap(), st(11, 0, 0));
        assert_eq!(st(MAX_L, MAX_C, 5).succ(), None);
        assert_eq!(st(1_763_201_730_123, 0, 1).instant(), "2025-11-15T10:15:30.123Z");
        assert_eq!(physical_ms("2025-11-15T10:15:30.123Z"), Some(1_763_201_730_123));
        assert_eq!(physical_ms("1969-12-31T23:59:59.999Z"), None);
        assert_eq!(physical_ms("not an instant"), None);
    }

    #[test]
    fn random_device_ids_are_never_reserved_and_differ() {
        let a = DeviceId::random();
        let b = DeviceId::random();
        assert!(!a.is_derived() && !b.is_derived());
        assert_ne!(a, b, "64 random bits twice in a row");
        assert_eq!(DeviceId::parse(&a.to_string()), Some(a));
    }
}
