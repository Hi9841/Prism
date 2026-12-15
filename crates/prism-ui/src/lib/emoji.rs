//! Monograms, monogram hues, natural sorting, and count formatting.

use std::cmp::Ordering;

/// Deterministic monogram hue (0..1) derived from a name.
pub fn hue_for_name(name: &str) -> f64 {
    let mut h: u32 = 0;
    for unit in name.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(unit as u32);
    }
    (h % 360) as f64 / 360.0
}

pub fn name_to_monogram(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if "()[]{}".contains(c) { ' ' } else { c }).collect();
    let words: Vec<&str> = cleaned
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_alphanumeric()))
        .collect();
    let monogram: String = match words.as_slice() {
        [] => return "?".into(),
        [only] => only.chars().take(2).collect(),
        [first, second, ..] => first.chars().take(1).chain(second.chars().take(1)).collect(),
    };
    monogram.to_uppercase()
}

/// Case-insensitive natural numeric comparison ("App 2" before "App 10"),
/// comparing digit runs and ASCII characters in place with zero heap allocation.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let mut ai = 0usize;
    let mut bi = 0usize;
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    loop {
        match (ab.get(ai).copied(), bb.get(bi).copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ba), Some(bb_byte)) if ba.is_ascii_digit() && bb_byte.is_ascii_digit() => {
                let a_start = ai;
                while ai < ab.len() && ab[ai].is_ascii_digit() {
                    ai += 1;
                }
                let b_start = bi;
                while bi < bb.len() && bb[bi].is_ascii_digit() {
                    bi += 1;
                }
                let da = &a[a_start..ai];
                let db = &b[b_start..bi];
                let sa = da.trim_start_matches('0');
                let sb = db.trim_start_matches('0');
                let ord = sa
                    .len()
                    .cmp(&sb.len())
                    .then_with(|| sa.cmp(sb))
                    .then_with(|| da.len().cmp(&db.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(ba), Some(bb_byte)) if ba < 0x80 && bb_byte < 0x80 => {
                ai += 1;
                bi += 1;
                let ord = ba.to_ascii_lowercase().cmp(&bb_byte.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            _ => {
                let Some(ca) = a[ai..].chars().next() else {
                    return Ordering::Less;
                };
                let Some(cb) = b[bi..].chars().next() else {
                    return Ordering::Greater;
                };
                ai += ca.len_utf8();
                bi += cb.len_utf8();
                let ord = ca.to_lowercase().cmp(cb.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Formats an integer with comma grouping (`1,234,567`).
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sort_orders_numbers_numerically() {
        assert_eq!(locale_compare("App 2", "App 10"), Ordering::Less);
        assert_eq!(locale_compare("beta", "Alpha"), Ordering::Greater);
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(name_to_monogram("Visual Studio Code"), "VS");
        assert_eq!(name_to_monogram("Notepad"), "NO");
    }
}
