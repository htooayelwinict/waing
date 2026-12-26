//! Parse quoted command evidence without executing it.
/// Split the complete command, including quoted paths used by deep checkpoints.
pub fn shell_words(command: &str) -> Option<Vec<String>> {
    let (mut word, mut words) = (String::new(), Vec::new());
    let (mut chars, mut started, mut quote) = (command.chars(), false, None);
    while let Some(c) = chars.next() {
        match (quote, c) {
            // shlex separates words at ASCII blanks only.
            (None, ' ' | '\t' | '\r' | '\n') => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, '\'') | (None, '"') => (quote, started) = (Some(c), true),
            (Some(q), c) if c == q => quote = None,
            (None, '\\') | (Some('"'), '\\') => {
                started = true;
                match chars.next() {
                    // In double quotes only a quote or a backslash is escaped.
                    Some(next) if quote.is_none() || matches!(next, '"' | '\\') => {
                        word.push(next)
                    }
                    Some(next) => word.extend(['\\', next]),
                    None if quote.is_none() => return None,
                    None => word.push('\\'),
                }
            }
            (_, c) => {
                started = true;
                word.push(c)
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}
