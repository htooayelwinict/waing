// Validate against the source before dispatch. Value silently coalesces duplicate
// object members and may round a number through f64. Count member separators
// outside strings and compare the exact decimal values of numeric lexemes.
use serde_json::Value;

fn fields(v: &Value) -> usize {
    match v {
        Value::Object(m) => m.len() + m.values().map(fields).sum::<usize>(),
        Value::Array(a) => a.iter().map(fields).sum(),
        _ => 0,
    }
}

fn decimal(raw: &str) -> Option<(String, i64)> {
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i64>().ok()?),
        None => (raw, 0),
    };
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{}{frac}", whole.trim_start_matches('-'));
    let significant = digits.trim_end_matches('0');
    if significant.is_empty() {
        return Some((String::new(), 0));
    }
    let scale = exponent
        .checked_sub(frac.len() as i64)?
        .checked_add((digits.len() - significant.len()) as i64)?;
    let sign = if raw.starts_with('-') { "-" } else { "" };
    Some((
        format!("{sign}{}", significant.trim_start_matches('0')),
        scale,
    ))
}

fn exact(raw: &str) -> bool {
    let Ok(number) = serde_json::from_str::<serde_json::Number>(raw) else {
        return false;
    };
    if number.is_f64() && !raw.contains(['.', 'e', 'E']) {
        return false;
    }
    decimal(raw).is_some_and(|original| Some(original) == decimal(&number.to_string()))
}

pub(super) fn lossless(line: &str, request: &Value) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b':' => count += 1,
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < bytes.len()
                    && matches!(bytes[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                {
                    i += 1;
                }
                if !exact(&line[start..i]) {
                    return false;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    count == fields(request)
}
