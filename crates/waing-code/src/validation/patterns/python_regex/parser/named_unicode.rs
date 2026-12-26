//! Single-character names accepted by CPython 3.13 (Unicode 15.1).
//!
//! The sorted NAME<TAB>HEX table uses unicodedata.name for canonical names
//! and CPython's Unicode name capsule for aliases (slots F0000–F01D8).
//! Every row was checked with unicodedata.lookup in CPython 3.13.13.
//! Named sequences resolve to multiple characters and are excluded by re.
//! CJK, Tangut and Hangul use algorithmic lookup to keep the table small.
//! Unicode character names and aliases are from the Unicode Character
//! Database 15.1.0, © 2023 Unicode, Inc. (https://www.unicode.org/terms_of_use.html).
//! See named_unicode_provenance.md for derivation and local distribution notices.

const NAMES: &str = include_str!("named_unicode_data.txt");

const CJK_RANGES: &[(u32, u32)] = &[
    (0x3400, 0x4dbf),
    (0x4e00, 0x9fff),
    (0x20000, 0x2a6df),
    (0x2a700, 0x2b739),
    (0x2b740, 0x2b81d),
    (0x2b820, 0x2cea1),
    (0x2ceb0, 0x2ebe0),
    (0x2ebf0, 0x2ee5d),
    (0x30000, 0x3134a),
    (0x31350, 0x323af),
];
const TANGUT_RANGES: &[(u32, u32)] = &[(0x17000, 0x187f7), (0x18d00, 0x18d08)];

pub(super) fn lookup(name: &str) -> Option<u32> {
    if !name.is_ascii() {
        return None;
    }
    let name = name.to_ascii_uppercase();
    if let Some(digits) = name.strip_prefix("CJK UNIFIED IDEOGRAPH-") {
        return numbered(digits, CJK_RANGES);
    }
    if let Some(digits) = name.strip_prefix("TANGUT IDEOGRAPH-") {
        return numbered(digits, TANGUT_RANGES);
    }
    if let Some(syllable) = name.strip_prefix("HANGUL SYLLABLE ") {
        return hangul(syllable);
    }
    listed(&name)
}

fn numbered(digits: &str, ranges: &[(u32, u32)]) -> Option<u32> {
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let scalar = u32::from_str_radix(digits, 16).ok()?;
    ranges
        .iter()
        .any(|&(start, end)| (start..=end).contains(&scalar))
        .then_some(scalar)
}

fn hangul(syllable: &str) -> Option<u32> {
    // The Unicode Hangul syllable name algorithm, using Jamo short names.
    const LEADS: [&str; 19] = [
        "G", "GG", "N", "D", "DD", "R", "M", "B", "BB", "S", "SS", "", "J", "JJ", "C", "K", "T",
        "P", "H",
    ];
    const VOWELS: [&str; 21] = [
        "A", "AE", "YA", "YAE", "EO", "E", "YEO", "YE", "O", "WA", "WAE", "OE", "YO", "U", "WEO",
        "WE", "WI", "YU", "EU", "YI", "I",
    ];
    const TAILS: [&str; 28] = [
        "", "G", "GG", "GS", "N", "NJ", "NH", "D", "L", "LG", "LM", "LB", "LS", "LT", "LP", "LH",
        "M", "B", "BS", "S", "SS", "NG", "J", "C", "K", "T", "P", "H",
    ];
    for (lead, &prefix) in LEADS.iter().enumerate() {
        let Some(rest) = syllable.strip_prefix(prefix) else {
            continue;
        };
        for (vowel, &prefix) in VOWELS.iter().enumerate() {
            if let Some(tail) = rest.strip_prefix(prefix)
                && let Some(tail) = TAILS.iter().position(|&part| part == tail)
            {
                return Some(0xac00 + ((lead * VOWELS.len() + vowel) * TAILS.len() + tail) as u32);
            }
        }
    }
    None
}

fn listed(name: &str) -> Option<u32> {
    // Binary search complete rows in the ASCII table without a per-row index.
    let mut rows = NAMES;
    while !rows.is_empty() {
        let mid = rows.len() / 2;
        let start = rows[..mid].rfind('\n').map_or(0, |i| i + 1);
        let end = mid + rows[mid..].find('\n')?;
        let (key, scalar) = rows[start..end].split_once('\t')?;
        match name.cmp(key) {
            std::cmp::Ordering::Less => rows = &rows[..start],
            std::cmp::Ordering::Greater => rows = &rows[end + 1..],
            std::cmp::Ordering::Equal => return u32::from_str_radix(scalar, 16).ok(),
        }
    }
    None
}
