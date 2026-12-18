//! Fractional ordering keys (`docs/spec.md` §8, rule FK-1): a port of rocicorp/fractional-indexing
//! 4.0.0 (`src/index.js`, CC0, itself based on D. Greenspan's "Implementing Fractional Indexing") restricted to
//! the library's default alphabets: base-62 digits `0-9A-Za-z` and the integer-part heads `A-Z` (negative,
//! longest first) followed by `a-z` (positive). Keys compare by bytes.
//!
//! Differences from the library, all on inputs it calls invalid or that our callers never pass:
//! - a key must consist of alphabet characters only (the library does not check characters after the head);
//! - `generate_key_between(a, b)` with `a > b` is an error. The library swaps the two since 3.3.0 as a
//!   convenience; here a reversed pair is a caller bug, and the spec lists `a >= b` as an error case.
//!
//! Keys are generated only on the writing device (FK-1), so this code never needs to agree with another
//! device's version of it; the cross-check against the library (`tests/data/frac-rocicorp-4.0.0.json`)
//! keeps it honest anyway.

use std::fmt;

const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const ZERO: u8 = b'0';
const LAST: u8 = b'z';
/// `A` followed by 26 zeros: the smallest integer, which is not a valid key (nothing sorts below it).
const SMALLEST_INTEGER: &str = "A00000000000000000000000000";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FracError(pub String);

impl fmt::Display for FracError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn err<T>(message: String) -> Result<T, FracError> {
    Err(FracError(message))
}

fn digit(c: u8) -> Option<usize> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as usize),
        b'A'..=b'Z' => Some((c - b'A') as usize + 10),
        b'a'..=b'z' => Some((c - b'a') as usize + 36),
        _ => None,
    }
}

/// Length of the integer part announced by its head: `a` = 2 ... `z` = 27, `Z` = 2 ... `A` = 27.
fn integer_length(head: u8) -> Result<usize, FracError> {
    match head {
        b'a'..=b'z' => Ok((head - b'a') as usize + 2),
        b'A'..=b'Z' => Ok((b'Z' - head) as usize + 2),
        _ => err(format!("invalid order key head: {}", head as char)),
    }
}

fn integer_part(key: &[u8]) -> Result<&[u8], FracError> {
    let Some(&head) = key.first() else { return err("invalid order key: (empty)".into()) };
    let n = integer_length(head)?;
    if n > key.len() {
        return err(format!("invalid order key: {}", String::from_utf8_lossy(key)));
    }
    Ok(&key[..n])
}

fn validate(key: &str) -> Result<(), FracError> {
    let bytes = key.as_bytes();
    if key == SMALLEST_INTEGER {
        return err(format!("invalid order key: {key}"));
    }
    let int = integer_part(bytes)?;
    if !bytes[1..].iter().all(|&c| digit(c).is_some()) {
        return err(format!("invalid order key: {key}"));
    }
    let fraction = &bytes[int.len()..];
    if fraction.last() == Some(&ZERO) {
        return err(format!("invalid order key: {key}"));
    }
    Ok(())
}

/// FK-1's validator: a key this module could have produced.
pub fn is_valid_key(key: &str) -> bool {
    validate(key).is_ok()
}

/// A digit string strictly between `a` and `b` (`None` = the end), with no trailing zero.
fn midpoint(a: &[u8], b: Option<&[u8]>) -> Result<Vec<u8>, FracError> {
    if let Some(b) = b
        && a >= b
    {
        return err(format!("{} >= {}", String::from_utf8_lossy(a), String::from_utf8_lossy(b)));
    }
    if a.last() == Some(&ZERO) || b.is_some_and(|b| b.last() == Some(&ZERO)) {
        return err("trailing zero".into());
    }
    if let Some(b) = b.filter(|b| !b.is_empty()) {
        // Remove the longest common prefix, padding `a` with zeros (`b` cannot end before `a` inside it).
        let mut n = 0;
        while n < b.len() && a.get(n).copied().unwrap_or(ZERO) == b[n] {
            n += 1;
        }
        if n > 0 {
            let mut out = b[..n].to_vec();
            out.extend(midpoint(&a[n.min(a.len())..], Some(&b[n..]))?);
            return Ok(out);
        }
    }
    // The first digits (or the lack of one) differ.
    let digit_a = match a.first() {
        Some(&c) => digit(c).ok_or_else(|| FracError(format!("invalid digit: {}", c as char)))?,
        None => 0,
    };
    let digit_b = match b {
        Some(b) => match b.first() {
            Some(&c) => digit(c).ok_or_else(|| FracError(format!("invalid digit: {}", c as char)))?,
            None => return err("empty upper bound".into()),
        },
        None => DIGITS.len(),
    };
    if digit_b - digit_a > 1 {
        // JavaScript's Math.round(0.5 * (a + b)) rounds a half up.
        return Ok(vec![DIGITS[(digit_a + digit_b).div_ceil(2)]]);
    }
    // The first digits are consecutive.
    if let Some(b) = b
        && b.len() > 1
    {
        return Ok(b[..1].to_vec());
    }
    // `b` is the end or a single digit: keep `a`'s first digit and go one level deeper.
    let mut out = vec![DIGITS[digit_a]];
    out.extend(midpoint(a.get(1..).unwrap_or(&[]), None)?);
    Ok(out)
}

fn validate_integer(int: &[u8]) -> Result<(), FracError> {
    if int.len() != integer_length(int[0])? {
        return err(format!("invalid integer part of order key: {}", String::from_utf8_lossy(int)));
    }
    Ok(())
}

/// The next integer, `None` past the largest (`z` followed by 26 `z`s).
fn increment_integer(x: &[u8]) -> Result<Option<Vec<u8>>, FracError> {
    validate_integer(x)?;
    let head = x[0];
    let mut trailing = 0;
    for i in (1..x.len()).rev() {
        let d = digit(x[i]).unwrap_or(0) + 1;
        if d == DIGITS.len() {
            trailing += 1;
        } else {
            let mut out = x[..i].to_vec();
            out.push(DIGITS[d]);
            out.extend(std::iter::repeat_n(ZERO, trailing));
            return Ok(Some(out));
        }
    }
    // Carry out of the whole digit run: the head moves one step up, the run grows or shrinks with it.
    let next = match head {
        b'z' => return Ok(None),
        b'Z' => b'a',
        h => h + 1,
    };
    let run = match integer_length(next)?.cmp(&integer_length(head)?) {
        std::cmp::Ordering::Greater => trailing + 1,
        std::cmp::Ordering::Less => trailing - 1,
        std::cmp::Ordering::Equal => trailing,
    };
    let mut out = vec![next];
    out.extend(std::iter::repeat_n(ZERO, run));
    Ok(Some(out))
}

/// The previous integer, `None` below the smallest.
fn decrement_integer(x: &[u8]) -> Result<Option<Vec<u8>>, FracError> {
    validate_integer(x)?;
    let head = x[0];
    let mut trailing = 0;
    for i in (1..x.len()).rev() {
        match digit(x[i]).unwrap_or(0).checked_sub(1) {
            None => trailing += 1,
            Some(d) => {
                let mut out = x[..i].to_vec();
                out.push(DIGITS[d]);
                out.extend(std::iter::repeat_n(LAST, trailing));
                return Ok(Some(out));
            }
        }
    }
    let previous = match head {
        b'A' => return Ok(None),
        b'a' => b'Z',
        h => h - 1,
    };
    let run = match integer_length(previous)?.cmp(&integer_length(head)?) {
        std::cmp::Ordering::Greater => trailing + 1,
        std::cmp::Ordering::Less => trailing - 1,
        std::cmp::Ordering::Equal => trailing,
    };
    let mut out = vec![previous];
    out.extend(std::iter::repeat_n(LAST, run));
    Ok(Some(out))
}

fn text(bytes: Vec<u8>) -> String {
    // Every byte comes from DIGITS or from a validated (ASCII) key.
    String::from_utf8(bytes).unwrap_or_default()
}

/// A key strictly between `a` and `b` (`None` = the start / the end). `generateKeyBetween`.
pub fn generate_key_between(a: Option<&str>, b: Option<&str>) -> Result<String, FracError> {
    if let Some(a) = a {
        validate(a)?;
    }
    if let Some(b) = b {
        validate(b)?;
    }
    if let (Some(a), Some(b)) = (a, b)
        && a >= b
    {
        return err(format!("{a} >= {b}"));
    }
    match (a, b) {
        (None, None) => Ok("a0".into()),
        (None, Some(b)) => {
            let ib = integer_part(b.as_bytes())?;
            let fb = &b.as_bytes()[ib.len()..];
            if ib == SMALLEST_INTEGER.as_bytes() {
                let mut out = ib.to_vec();
                out.extend(midpoint(&[], Some(fb))?);
                return Ok(text(out));
            }
            if ib.len() < b.len() {
                return Ok(text(ib.to_vec()));
            }
            decrement_integer(ib)?.map(text).ok_or_else(|| FracError("cannot decrement any more".into()))
        }
        (Some(a), None) => {
            let ia = integer_part(a.as_bytes())?;
            let fa = &a.as_bytes()[ia.len()..];
            match increment_integer(ia)? {
                Some(i) => Ok(text(i)),
                None => {
                    let mut out = ia.to_vec();
                    out.extend(midpoint(fa, None)?);
                    Ok(text(out))
                }
            }
        }
        (Some(a), Some(b)) => {
            let (ia, ib) = (integer_part(a.as_bytes())?, integer_part(b.as_bytes())?);
            let (fa, fb) = (&a.as_bytes()[ia.len()..], &b.as_bytes()[ib.len()..]);
            if ia == ib {
                let mut out = ia.to_vec();
                out.extend(midpoint(fa, Some(fb))?);
                return Ok(text(out));
            }
            let i = increment_integer(ia)?.ok_or_else(|| FracError("cannot increment any more".into()))?;
            if i.as_slice() < b.as_bytes() {
                return Ok(text(i));
            }
            let mut out = ia.to_vec();
            out.extend(midpoint(fa, None)?);
            Ok(text(out))
        }
    }
}

/// `n` distinct keys in increasing order strictly between `a` and `b`. `generateNKeysBetween`.
pub fn generate_n_keys_between(a: Option<&str>, b: Option<&str>, n: usize) -> Result<Vec<String>, FracError> {
    match n {
        0 => return Ok(Vec::new()),
        1 => return Ok(vec![generate_key_between(a, b)?]),
        _ => {}
    }
    match (a, b) {
        (_, None) => {
            let mut c = generate_key_between(a, None)?;
            let mut out = vec![c.clone()];
            for _ in 1..n {
                c = generate_key_between(Some(&c), None)?;
                out.push(c.clone());
            }
            Ok(out)
        }
        (None, Some(b)) => {
            let mut c = generate_key_between(None, Some(b))?;
            let mut out = vec![c.clone()];
            for _ in 1..n {
                c = generate_key_between(None, Some(&c))?;
                out.push(c.clone());
            }
            out.reverse();
            Ok(out)
        }
        (Some(a), Some(b)) => {
            let mid = n / 2;
            let c = generate_key_between(Some(a), Some(b))?;
            let mut out = generate_n_keys_between(Some(a), Some(&c), mid)?;
            out.push(c.clone());
            out.extend(generate_n_keys_between(Some(&c), Some(b), n - mid - 1)?);
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn between(a: Option<&str>, b: Option<&str>) -> String {
        generate_key_between(a, b).unwrap_or_else(|e| format!("error: {e}"))
    }

    #[test]
    fn readme_examples() {
        assert_eq!(between(None, None), "a0");
        assert_eq!(between(Some("a0"), None), "a1");
        assert_eq!(between(Some("a1"), None), "a2");
        assert_eq!(between(None, Some("a0")), "Zz");
        assert_eq!(between(Some("a1"), Some("a2")), "a1V");
        assert_eq!(generate_n_keys_between(None, None, 2).unwrap(), ["a0", "a1"]);
        assert_eq!(generate_n_keys_between(Some("a1"), None, 2).unwrap(), ["a2", "a3"]);
        assert_eq!(generate_n_keys_between(None, Some("a0"), 2).unwrap(), ["Zy", "Zz"]);
        // The README's last example names its arguments `second, third`; with the keys it means (a0, a1):
        assert_eq!(generate_n_keys_between(Some("a0"), Some("a1"), 2).unwrap(), ["a0G", "a0V"]);
    }

    #[test]
    fn library_test_cases() {
        // From the library's own test file (as reproduced by its 4.0.0 build; tests/data has the full set).
        let cases = [
            (None, Some("Zz"), "Zy"),
            (Some("a0V"), Some("a1"), "a0l"),
            (Some("Zz"), Some("a0"), "ZzV"),
            (Some("Zz"), Some("a1"), "a0"),
            (None, Some("Y00"), "Xzzz"),
            (Some("bzz"), None, "c000"),
            (Some("a0"), Some("a0V"), "a0G"),
            (Some("a0"), Some("a0G"), "a08"),
            (Some("b125"), Some("b129"), "b127"),
            (Some("a0"), Some("a1V"), "a1"),
            (Some("Zz"), Some("a01"), "a0"),
            (None, Some("a0V"), "a0"),
            (None, Some("b999"), "b99"),
            (None, Some("A000000000000000000000000001"), "A000000000000000000000000000V"),
            (Some("zzzzzzzzzzzzzzzzzzzzzzzzzzy"), None, "zzzzzzzzzzzzzzzzzzzzzzzzzzz"),
            (Some("zzzzzzzzzzzzzzzzzzzzzzzzzzz"), None, "zzzzzzzzzzzzzzzzzzzzzzzzzzzV"),
        ];
        for (a, b, want) in cases {
            assert_eq!(between(a, b), want, "{a:?} {b:?}");
        }
    }

    #[test]
    fn invalid_inputs_are_errors() {
        for (a, b) in [
            (None, Some("A00000000000000000000000000")), // the smallest integer
            (Some("a00"), None),                         // trailing zero
            (Some("a00"), Some("a1")),
            (Some("0"), Some("1")), // bad head
            (Some("a1"), Some("a0")), // reversed (the library would swap)
            (Some("a0"), Some("a0")), // equal
            (None, Some("b")),        // too short for its head
            (Some(""), None),
            (Some("a0"), Some("a0-1")), // not an alphabet character
            (Some("a!"), None),
        ] {
            assert!(generate_key_between(a, b).is_err(), "{a:?} {b:?}");
        }
        assert!(!is_valid_key("a0z0"));
        assert!(is_valid_key("a0z"));
        assert!(is_valid_key("Zz") && is_valid_key("a0") && !is_valid_key("a"));
        assert!(generate_n_keys_between(Some("a1"), Some("a0"), 3).is_err());
    }

    #[test]
    fn many_keys_between_two_neighbours_stay_ordered_and_short() {
        let keys = generate_n_keys_between(Some("a0"), Some("a1"), 100).unwrap();
        assert_eq!(keys.len(), 100);
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(keys.first().unwrap().as_str() > "a0" && keys.last().unwrap().as_str() < "a1");
        assert!(keys.iter().all(|k| is_valid_key(k) && k.len() <= 4), "{keys:?}");
        // Appending 1000 times grows keys only logarithmically (variable-length integer part).
        let mut k = generate_key_between(None, None).unwrap();
        for _ in 0..1000 {
            let next = generate_key_between(Some(&k), None).unwrap();
            assert!(next > k);
            k = next;
        }
        assert!(k.len() <= 3, "{k}");
    }
}
