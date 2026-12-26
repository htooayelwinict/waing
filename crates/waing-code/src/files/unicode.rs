//! File-tool normalization matching the Python reference. The generated tables
//! contain full per-character decompositions, combining classes, and only the
//! reversible canonical pairs. See tests/reference/file_unicode.py.
use super::{HashMap, LazyLock, Result, WORK_LIMIT};

#[derive(serde::Deserialize)]
struct Tables {
    nfd: HashMap<char, String>,
    compatibility: HashMap<char, String>,
    classes: HashMap<char, u8>,
    pairs: HashMap<char, HashMap<char, char>>,
}
static DATA: LazyLock<Tables> = LazyLock::new(|| {
    serde_json::from_str(include_str!("unicode.json")).expect("generated Unicode tables")
});

fn compose(a: char, b: char) -> Option<char> {
    // Unicode canonical Hangul L+V and LV+T composition.
    let (x, y) = (a as u32, b as u32);
    if (0x1100..0x1113).contains(&x) && (0x1161..0x1176).contains(&y) {
        return char::from_u32(0xac00 + ((x - 0x1100) * 21 + (y - 0x1161)) * 28);
    }
    if (0xac00..=0xd7a3).contains(&x) && (x - 0xac00) % 28 == 0 && (0x11a8..0x11c3).contains(&y) {
        return char::from_u32(x + (y - 0x11a7));
    }
    DATA.pairs.get(&a)?.get(&b).copied()
}

fn normalize(text: &str, compatible: bool) -> Result<String> {
    if text.is_ascii() {
        return Ok(text.to_owned());
    }
    let mut chars = Vec::new();
    let mut marks = 0;
    // Sort each run of combining marks stably. Avoid quadratic insertion on
    // files consisting entirely of combining marks, and cap expansion too.
    let mut push = |c: char| -> Result<()> {
        if chars.len() == WORK_LIMIT {
            return Err(format!(
                "Unicode normalization exceeds {WORK_LIMIT} scalar working limit"
            ));
        }
        let class = if c.is_ascii() {
            0
        } else {
            DATA.classes.get(&c).copied().unwrap_or(0)
        };
        if class == 0 {
            chars[marks..].sort_by_key(|&(_, k)| k);
            marks = chars.len() + 1;
        }
        chars.push((c, class));
        Ok(())
    };
    for c in text.chars() {
        if c.is_ascii() {
            push(c)?;
        } else if ('가'..='힣').contains(&c) {
            let s = c as u32 - 0xac00;
            push(char::from_u32(0x1100 + s / 588).unwrap())?;
            push(char::from_u32(0x1161 + (s % 588) / 28).unwrap())?;
            if s % 28 != 0 {
                push(char::from_u32(0x11a7 + s % 28).unwrap())?
            }
        } else if let Some(parts) = (if compatible {
            DATA.compatibility.get(&c)
        } else {
            None
        })
        .or_else(|| DATA.nfd.get(&c))
        {
            for d in parts.chars() {
                push(d)?;
            }
        } else {
            push(c)?
        }
    }
    chars[marks..].sort_by_key(|&(_, k)| k);
    if compatible {
        // NFKC recomposes each starter with subsequent unblocked characters.
        let mut starter: Option<usize> = None;
        let mut previous = 0;
        let mut n = 0;
        for i in 0..chars.len() {
            let (c, class) = chars[i];
            if let Some(s) = starter
                && (previous == 0 || previous < class)
                && !c.is_ascii()
                && let Some(merged) = compose(chars[s].0, c)
            {
                chars[s].0 = merged;
                continue;
            }
            if class == 0 {
                starter = Some(n);
            }
            previous = class;
            chars[n] = (c, class);
            n += 1;
        }
        chars.truncate(n);
    }
    Ok(chars.into_iter().map(|(c, _)| c).collect())
}

pub(super) fn nfkc(text: &str) -> Result<String> {
    normalize(text, true)
}

pub(super) fn nfd(text: &str) -> Result<String> {
    normalize(text, false)
}
