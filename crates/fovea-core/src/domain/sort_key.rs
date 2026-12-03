//! Lexicographically ordered fractional indexing keys (`sort_key`).
//!
//! Uses a Greenspan-style signed base-62 integer prefix combined with a variable-length
//! base-62 fractional suffix so that:
//! - Standard ASCII / SQLite `BINARY` ordering (`ORDER BY sort_key ASC`) matches the
//!   intended logical order.
//! - Consecutive appends (`"a0"`, `"a1"`, ..., `"az"`, `"b00"`, ...) and consecutive
//!   prepends (`"Zz"`, `"Zy"`, ..., `"Z0"`, `"Yzz"`, ...) grow only logarithmically (`O(log N)`).
//! - Inserting between any two valid keys `prev < next` always produces a strictly
//!   ordered non-empty key `prev < key < next` without modifying sibling rows.

use crate::error::{CoreError, CoreResult};

/// Base-62 digits sorted strictly in ASCII byte order (`'0' < '9' < 'A' < 'Z' < 'a' < 'z'`).
const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Default first key generated when inserting into an empty sibling list.
pub const INITIAL_SORT_KEY: &str = "a0";

/// Reserved minimum integer prefix (`'A'` + 26 `'0'`s); never emitted bare so that
/// prepending before any valid key always has room via fractional suffixes.
const SMALLEST_INTEGER: &str = "A00000000000000000000000000";

/// Generates a non-empty fractional sort key strictly ordered between `prev` and `next`.
///
/// - `(None, None)` -> returns the initial key (`"a0"`).
/// - `(Some(prev), None)` -> returns a key strictly greater than `prev` (tail append).
/// - `(None, Some(next))` -> returns a key strictly less than `next` (head prepend).
/// - `(Some(prev), Some(next))` -> returns a key strictly satisfying `prev < key < next`.
///
/// Returns [`CoreError::Validation`] if either bound is empty/malformed or if `prev >= next`.
pub fn sort_key_between(prev: Option<&str>, next: Option<&str>) -> CoreResult<String> {
    let parsed_prev = match prev {
        Some(a) => Some((a, validate_sort_key(a)?)),
        None => None,
    };
    let parsed_next = match next {
        Some(b) => Some((b, validate_sort_key(b)?)),
        None => None,
    };

    if let (Some((a, _)), Some((b, _))) = (parsed_prev, parsed_next)
        && a >= b
    {
        return Err(CoreError::Validation(format!(
            "sort_key bounds must satisfy prev < next, got prev='{a}' and next='{b}'"
        )));
    }

    match (parsed_prev, parsed_next) {
        (None, None) => Ok(INITIAL_SORT_KEY.to_string()),
        (None, Some((b, (ib, fb)))) => {
            if ib == SMALLEST_INTEGER {
                return Ok(format!("{ib}{}", midpoint("", Some(fb))));
            }
            if ib < b {
                return Ok(ib.to_string());
            }
            match decrement_integer(ib) {
                Some(dec) if dec != SMALLEST_INTEGER => Ok(dec),
                _ => Ok(format!("{SMALLEST_INTEGER}{}", midpoint("", None))),
            }
        }
        (Some((_, (ia, fa))), None) => match increment_integer(ia) {
            Some(inc) => Ok(inc),
            None => Ok(format!("{ia}{}", midpoint(fa, None))),
        },
        (Some((_, (ia, fa))), Some((b, (ib, fb)))) => {
            if ia == ib {
                return Ok(format!("{ia}{}", midpoint(fa, Some(fb))));
            }
            let inc = increment_integer(ia)
                .expect("ia < ib guarantees ia is strictly below the maximum integer key");
            if inc.as_str() < b {
                Ok(inc)
            } else {
                Ok(format!("{ia}{}", midpoint(fa, None)))
            }
        }
    }
}

/// Generates `count` strictly increasing sort keys between `prev` and `next`.
///
/// Uses sequential appends/prepends when one bound is open (`O(log N)` key length)
/// and balanced binary subdivision when both bounds are fixed.
pub fn generate_n_sort_keys_between(
    prev: Option<&str>,
    next: Option<&str>,
    count: usize,
) -> CoreResult<Vec<String>> {
    if count == 0 {
        if let Some(a) = prev {
            validate_sort_key(a)?;
        }
        if let Some(b) = next {
            validate_sort_key(b)?;
        }
        if let (Some(a), Some(b)) = (prev, next)
            && a >= b
        {
            return Err(CoreError::Validation(format!(
                "sort_key bounds must satisfy prev < next, got prev='{a}' and next='{b}'"
            )));
        }
        return Ok(Vec::new());
    }

    if count == 1 {
        return Ok(vec![sort_key_between(prev, next)?]);
    }

    if next.is_none() {
        let mut out = Vec::with_capacity(count);
        let mut current = sort_key_between(prev, None)?;
        out.push(current.clone());
        for _ in 1..count {
            current = sort_key_between(Some(&current), None)?;
            out.push(current.clone());
        }
        return Ok(out);
    }

    if prev.is_none() {
        let mut out = Vec::with_capacity(count);
        let mut current = sort_key_between(None, next)?;
        out.push(current.clone());
        for _ in 1..count {
            current = sort_key_between(None, Some(&current))?;
            out.push(current.clone());
        }
        out.reverse();
        return Ok(out);
    }

    let mid_index = count / 2;
    let mid_key = sort_key_between(prev, next)?;
    let mut left = generate_n_sort_keys_between(prev, Some(&mid_key), mid_index)?;
    let right = generate_n_sort_keys_between(Some(&mid_key), next, count - mid_index - 1)?;
    left.push(mid_key);
    left.extend(right);
    Ok(left)
}

/// Returns `true` if `key` conforms to Fovea's canonical fractional sort-key format.
pub fn is_valid_sort_key(key: &str) -> bool {
    validate_sort_key(key).is_ok()
}

/// Validates a fractional sort key and splits it into `(integer_part, fractional_part)`.
fn validate_sort_key(key: &str) -> CoreResult<(&str, &str)> {
    if key.is_empty() {
        return Err(CoreError::Validation(
            "sort_key must not be empty".to_string(),
        ));
    }

    let bytes = key.as_bytes();
    let int_len = integer_part_len(bytes[0]).ok_or_else(|| {
        CoreError::Validation(format!(
            "invalid sort_key '{key}': must start with an ASCII letter A-Z or a-z"
        ))
    })?;

    if bytes.len() < int_len {
        return Err(CoreError::Validation(format!(
            "invalid sort_key '{key}': expected at least {int_len} bytes for prefix '{}'",
            bytes[0] as char
        )));
    }

    if !bytes[1..].iter().all(|&b| base62_index(b).is_some()) {
        return Err(CoreError::Validation(format!(
            "invalid sort_key '{key}': contains non-base62 characters"
        )));
    }

    if key == SMALLEST_INTEGER {
        return Err(CoreError::Validation(format!(
            "invalid sort_key '{key}': reserved minimum integer bound"
        )));
    }

    let (int_part, frac_part) = key.split_at(int_len);
    if frac_part.ends_with('0') {
        return Err(CoreError::Validation(format!(
            "invalid sort_key '{key}': fractional suffix must not end with '0'"
        )));
    }

    Ok((int_part, frac_part))
}

/// Returns the total byte length of the integer part (prefix letter + base-62 digits).
fn integer_part_len(head: u8) -> Option<usize> {
    match head {
        b'a'..=b'z' => Some((head - b'a') as usize + 2),
        b'A'..=b'Z' => Some((b'Z' - head) as usize + 2),
        _ => None,
    }
}

fn base62_index(byte: u8) -> Option<usize> {
    match byte {
        b'0'..=b'9' => Some((byte - b'0') as usize),
        b'A'..=b'Z' => Some((byte - b'A') as usize + 10),
        b'a'..=b'z' => Some((byte - b'a') as usize + 36),
        _ => None,
    }
}

fn increment_integer(int_part: &str) -> Option<String> {
    let bytes = int_part.as_bytes();
    let head = bytes[0];
    let mut digits = bytes[1..].to_vec();

    let mut carry = true;
    for slot in digits.iter_mut().rev() {
        if !carry {
            break;
        }
        let idx = base62_index(*slot).expect("validated base62 digit") + 1;
        if idx == BASE62.len() {
            *slot = b'0';
        } else {
            *slot = BASE62[idx];
            carry = false;
        }
    }

    if !carry {
        let mut out = String::with_capacity(bytes.len());
        out.push(head as char);
        out.push_str(std::str::from_utf8(&digits).expect("ASCII base62"));
        return Some(out);
    }

    if head == b'Z' {
        return Some(INITIAL_SORT_KEY.to_string());
    }
    if head == b'z' {
        return None;
    }

    let next_head = head + 1;
    let next_digit_len = if next_head > b'a' {
        digits.len() + 1
    } else {
        digits.len() - 1
    };

    let mut out = String::with_capacity(1 + next_digit_len);
    out.push(next_head as char);
    for _ in 0..next_digit_len {
        out.push('0');
    }
    Some(out)
}

fn decrement_integer(int_part: &str) -> Option<String> {
    let bytes = int_part.as_bytes();
    let head = bytes[0];
    let mut digits = bytes[1..].to_vec();

    let mut borrow = true;
    for slot in digits.iter_mut().rev() {
        if !borrow {
            break;
        }
        let idx = base62_index(*slot).expect("validated base62 digit");
        if idx == 0 {
            *slot = b'z';
        } else {
            *slot = BASE62[idx - 1];
            borrow = false;
        }
    }

    if !borrow {
        let mut out = String::with_capacity(bytes.len());
        out.push(head as char);
        out.push_str(std::str::from_utf8(&digits).expect("ASCII base62"));
        return Some(out);
    }

    if head == b'a' {
        return Some("Zz".to_string());
    }
    if head == b'A' {
        return None;
    }

    let prev_head = head - 1;
    let prev_digit_len = if prev_head < b'Z' {
        digits.len() + 1
    } else {
        digits.len() - 1
    };

    let mut out = String::with_capacity(1 + prev_digit_len);
    out.push(prev_head as char);
    for _ in 0..prev_digit_len {
        out.push('z');
    }
    Some(out)
}

/// Computes a non-empty base-62 fractional suffix strictly between `a` and `b`
/// (where `b = None` represents the upper limit `1.0`). Never ends with `'0'`.
fn midpoint(a: &str, mut b: Option<&str>) -> String {
    let a_bytes = a.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;

    loop {
        let digit_a = if i < a_bytes.len() {
            base62_index(a_bytes[i]).expect("validated base62 digit")
        } else {
            0
        };

        let digit_b = match b {
            Some(b_str) => {
                let b_bytes = b_str.as_bytes();
                debug_assert!(
                    i < b_bytes.len(),
                    "validated fractional bounds guarantee b diverges before ending"
                );
                base62_index(b_bytes[i]).expect("validated base62 digit")
            }
            None => BASE62.len(),
        };

        if digit_a == digit_b {
            out.push(BASE62[digit_a] as char);
            i += 1;
            continue;
        }

        if digit_b - digit_a > 1 {
            let mid = (digit_a + digit_b) / 2;
            out.push(BASE62[mid] as char);
            return out;
        }

        // Adjacent digits (`digit_b == digit_a + 1`): emit `digit_a` and drop the upper
        // bound since every subsequent digit keeps the key strictly below `b`.
        out.push(BASE62[digit_a] as char);
        b = None;
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_append_prepend_and_midpoint_keys_are_strictly_ordered() {
        let k0 = sort_key_between(None, None).expect("initial key");
        assert_eq!(k0, "a0");

        let k1 = sort_key_between(Some(&k0), None).expect("append after a0");
        assert_eq!(k1, "a1");
        assert!(k0 < k1);

        let k_head = sort_key_between(None, Some(&k0)).expect("prepend before a0");
        assert_eq!(k_head, "Zz");
        assert!(k_head < k0);

        let k_mid = sort_key_between(Some(&k0), Some(&k1)).expect("between a0 and a1");
        assert!(k0 < k_mid && k_mid < k1);
        assert!(is_valid_sort_key(&k_mid));

        let k_mid_cross = sort_key_between(Some(&k_head), Some(&k0)).expect("between Zz and a0");
        assert!(k_head < k_mid_cross && k_mid_cross < k0);
    }

    #[test]
    fn repeated_appends_and_prepends_stay_compact_and_strictly_ordered() {
        // 500 consecutive tail appends across base-62 rollover boundaries (`az` -> `b00`, etc.)
        let mut appended = vec![sort_key_between(None, None).unwrap()];
        for _ in 0..500 {
            let next = sort_key_between(appended.last().map(String::as_str), None).unwrap();
            assert!(!next.is_empty());
            assert!(appended.last().unwrap() < &next);
            assert!(is_valid_sort_key(&next));
            appended.push(next);
        }
        assert!(
            appended.last().unwrap().len() <= 4,
            "500 appends should stay O(log N) compact, got '{}'",
            appended.last().unwrap()
        );

        // 500 consecutive head prepends across negative integer rollovers (`Z0` -> `Yzz`, etc.)
        let mut prepended = vec![sort_key_between(None, None).unwrap()];
        for _ in 0..500 {
            let prev = sort_key_between(None, prepended.last().map(String::as_str)).unwrap();
            assert!(!prev.is_empty());
            assert!(&prev < prepended.last().unwrap());
            assert!(is_valid_sort_key(&prev));
            prepended.push(prev);
        }
        assert!(
            prepended.last().unwrap().len() <= 4,
            "500 prepends should stay O(log N) compact, got '{}'",
            prepended.last().unwrap()
        );
    }

    #[test]
    fn repeated_midpoint_insertions_never_collide_or_emit_trailing_zero() {
        let mut left = sort_key_between(None, None).unwrap();
        let right = sort_key_between(Some(&left), None).unwrap();

        // Repeatedly insert immediately after `left` (worst-case right-leaning bisection)
        for _ in 0..200 {
            let mid = sort_key_between(Some(&left), Some(&right)).unwrap();
            assert!(!mid.is_empty());
            assert!(left < mid, "expected {left} < {mid}");
            assert!(mid < right, "expected {mid} < {right}");
            assert!(is_valid_sort_key(&mid));
            left = mid;
        }

        // Repeatedly insert immediately before `right` (worst-case left-leaning bisection)
        let fixed_left = sort_key_between(None, None).unwrap();
        let mut shrinking_right = sort_key_between(Some(&fixed_left), None).unwrap();
        for _ in 0..200 {
            let mid = sort_key_between(Some(&fixed_left), Some(&shrinking_right)).unwrap();
            assert!(!mid.is_empty());
            assert!(fixed_left < mid, "expected {fixed_left} < {mid}");
            assert!(mid < shrinking_right, "expected {mid} < {shrinking_right}");
            assert!(is_valid_sort_key(&mid));
            shrinking_right = mid;
        }
    }

    #[test]
    fn extreme_integer_bounds_still_allow_prepend_and_append_via_fractions() {
        let near_min = "A00000000000000000000000001";
        let before_min = sort_key_between(None, Some(near_min)).expect("prepend before near_min");
        assert!(before_min.as_str() < near_min);
        let before_again =
            sort_key_between(None, Some(&before_min)).expect("prepend inside SMALLEST_INTEGER");
        assert!(before_again < before_min);

        let max_int = "zzzzzzzzzzzzzzzzzzzzzzzzzzz";
        let after_max = sort_key_between(Some(max_int), None).expect("append after max_int");
        assert!(max_int < after_max.as_str());
        let after_again = sort_key_between(Some(&after_max), None).expect("append again after max");
        assert!(after_max < after_again);
    }

    #[test]
    fn generate_n_sort_keys_produces_balanced_strictly_increasing_sequence() {
        let bulk = generate_n_sort_keys_between(Some("a0"), Some("a1"), 25).unwrap();
        assert_eq!(bulk.len(), 25);
        assert!("a0" < bulk[0].as_str());
        assert!(bulk.last().unwrap().as_str() < "a1");
        for pair in bulk.windows(2) {
            assert!(pair[0] < pair[1], "expected {} < {}", pair[0], pair[1]);
            assert!(is_valid_sort_key(&pair[0]));
        }

        let head_bulk = generate_n_sort_keys_between(None, Some("a0"), 10).unwrap();
        assert_eq!(head_bulk.len(), 10);
        assert!(head_bulk.last().unwrap().as_str() < "a0");
        for pair in head_bulk.windows(2) {
            assert!(pair[0] < pair[1]);
        }

        let tail_bulk = generate_n_sort_keys_between(Some("a0"), None, 10).unwrap();
        assert_eq!(tail_bulk.len(), 10);
        assert!("a0" < tail_bulk[0].as_str());
        for pair in tail_bulk.windows(2) {
            assert!(pair[0] < pair[1]);
        }
    }

    #[test]
    fn invalid_or_inverted_bounds_are_rejected_with_validation_error() {
        for invalid in ["", "0a", "a", "a00", "a0V0", "a0-1", SMALLEST_INTEGER] {
            assert!(
                matches!(
                    sort_key_between(Some(invalid), None),
                    Err(CoreError::Validation(_))
                ),
                "expected rejection for prev='{invalid}'"
            );
            assert!(
                matches!(
                    sort_key_between(None, Some(invalid)),
                    Err(CoreError::Validation(_))
                ),
                "expected rejection for next='{invalid}'"
            );
        }

        assert!(matches!(
            sort_key_between(Some("a1"), Some("a1")),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            sort_key_between(Some("a2"), Some("a1")),
            Err(CoreError::Validation(_))
        ));
    }
}
