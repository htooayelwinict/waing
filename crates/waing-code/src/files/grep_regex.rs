// Grep only needs to know whether any substring matches. Compile the regular
// subset of Python re to a Thompson NFA. Captures and greediness cannot affect
// this answer. Reject unsupported extensions (lookaround, backreferences, etc.)
// rather than treating them as literals. No subprocess or ambient file access.
use super::{Result, check};
const LIMIT: &str = "Regular expression exceeds complexity limit";
const MAX: usize = 4096;

#[derive(Clone, Copy)]
enum Char {
    Range(char, char),
    Category(char),
}
fn word(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}
// Python 3.13 (Unicode 15.1) uses Nd for \d, excluding e.g. superscripts.
// Each decimal block starts at a zero and contains ten consecutive digits.
// Generated with [hex(c) for c in range(0x110000) if unicodedata.decimal(chr(c),-1)==0].
fn decimal(c: char) -> bool {
    const ZERO: &[u32] = &[
        0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
        0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
        0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
        0xff10, 0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0,
        0x11650, 0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x11f50, 0x16a60,
        0x16ac0, 0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0,
        0x1e950, 0x1fbf0,
    ];
    let n = c as u32;
    let i = ZERO.partition_point(|&z| z <= n);
    i > 0 && n - ZERO[i - 1] < 10
}
// Nontrivial Python 3.13 re.IGNORECASE classes. Group Unicode scalars
// by the minimum of _sre.unicode_tolower and re._casefix._EXTRA_CASES
// for that lower scalar. Omit ordinary reciprocal upper/lower pairs.
fn special(lower: char) -> &'static [char] {
    match lower {
        'i' | 'ı' => &['i', 'I', 'İ', 'ı'],
        'k' => &['k', 'K', 'K'],
        's' | 'ſ' => &['s', 'S', 'ſ'],
        'µ' | 'μ' => &['µ', 'Μ', 'μ'],
        'å' => &['å', 'Å', 'Å'],
        'ß' => &['ß', 'ẞ'],
        'ǆ' => &['ǆ', 'Ǆ', 'ǅ'],
        'ǉ' => &['ǉ', 'Ǉ', 'ǈ'],
        'ǌ' => &['ǌ', 'Ǌ', 'ǋ'],
        'ǳ' => &['ǳ', 'Ǳ', 'ǲ'],
        'ͅ' | 'ι' | 'ι' => &['ͅ', 'Ι', 'ι', 'ι'],
        'ΐ' | 'ΐ' => &['ΐ', 'ΐ'],
        'β' | 'ϐ' => &['β', 'Β', 'ϐ'],
        'ε' | 'ϵ' => &['ε', 'Ε', 'ϵ'],
        'θ' | 'ϑ' => &['θ', 'Θ', 'ϑ', 'ϴ'],
        'κ' | 'ϰ' => &['κ', 'Κ', 'ϰ'],
        'π' | 'ϖ' => &['π', 'Π', 'ϖ'],
        'ρ' | 'ϱ' => &['ρ', 'Ρ', 'ϱ'],
        'ς' | 'σ' => &['ς', 'Σ', 'σ'],
        'φ' | 'ϕ' => &['φ', 'Φ', 'ϕ'],
        'ω' => &['ω', 'Ω', 'Ω'],
        'ΰ' | 'ΰ' => &['ΰ', 'ΰ'],
        'в' | 'ᲀ' => &['в', 'В', 'ᲀ'],
        'д' | 'ᲁ' => &['д', 'Д', 'ᲁ'],
        'о' | 'ᲂ' => &['о', 'О', 'ᲂ'],
        'с' | 'ᲃ' => &['с', 'С', 'ᲃ'],
        'т' | 'ᲄ' | 'ᲅ' => &['т', 'Т', 'ᲄ', 'ᲅ'],
        'ъ' | 'ᲆ' => &['ъ', 'Ъ', 'ᲆ'],
        'ѣ' | 'ᲇ' => &['ѣ', 'Ѣ', 'ᲇ'],
        'ᲈ' | 'ꙋ' => &['ᲈ', 'Ꙋ', 'ꙋ'],
        'ṡ' | 'ẛ' => &['ṡ', 'Ṡ', 'ẛ'],
        'ᾀ' => &['ᾀ', 'ᾈ'],
        'ᾁ' => &['ᾁ', 'ᾉ'],
        'ᾂ' => &['ᾂ', 'ᾊ'],
        'ᾃ' => &['ᾃ', 'ᾋ'],
        'ᾄ' => &['ᾄ', 'ᾌ'],
        'ᾅ' => &['ᾅ', 'ᾍ'],
        'ᾆ' => &['ᾆ', 'ᾎ'],
        'ᾇ' => &['ᾇ', 'ᾏ'],
        'ᾐ' => &['ᾐ', 'ᾘ'],
        'ᾑ' => &['ᾑ', 'ᾙ'],
        'ᾒ' => &['ᾒ', 'ᾚ'],
        'ᾓ' => &['ᾓ', 'ᾛ'],
        'ᾔ' => &['ᾔ', 'ᾜ'],
        'ᾕ' => &['ᾕ', 'ᾝ'],
        'ᾖ' => &['ᾖ', 'ᾞ'],
        'ᾗ' => &['ᾗ', 'ᾟ'],
        'ᾠ' => &['ᾠ', 'ᾨ'],
        'ᾡ' => &['ᾡ', 'ᾩ'],
        'ᾢ' => &['ᾢ', 'ᾪ'],
        'ᾣ' => &['ᾣ', 'ᾫ'],
        'ᾤ' => &['ᾤ', 'ᾬ'],
        'ᾥ' => &['ᾥ', 'ᾭ'],
        'ᾦ' => &['ᾦ', 'ᾮ'],
        'ᾧ' => &['ᾧ', 'ᾯ'],
        'ᾳ' => &['ᾳ', 'ᾼ'],
        'ῃ' => &['ῃ', 'ῌ'],
        'ῳ' => &['ῳ', 'ῼ'],
        'ﬅ' | 'ﬆ' => &['ﬅ', 'ﬆ'],
        _ => &[],
    }
}

pub(super) fn fold(c: char) -> char {
    let lower = c.to_lowercase().next().unwrap();
    special(lower).first().copied().unwrap_or(lower)
}

impl Char {
    fn matches(self, c: char, insensitive: bool) -> bool {
        match self {
            Self::Range(a, b) => {
                let inside = |x| a <= x && x <= b;
                if inside(c) || !insensitive {
                    return inside(c);
                }
                if a == b {
                    return fold(c) == fold(a);
                }
                let lower = c.to_lowercase().next().unwrap();
                let group = special(lower);
                if !group.is_empty() {
                    return group.iter().copied().any(inside);
                }
                let mut upper = lower.to_uppercase();
                let single = upper.next().unwrap();
                inside(lower) || (upper.next().is_none() && inside(single))
            }
            Self::Category(k) => {
                let yes = match k.to_ascii_lowercase() {
                    'w' => word(c),
                    's' => c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c),
                    'd' => decimal(c),
                    _ => unreachable!(),
                };
                yes != k.is_ascii_uppercase()
            }
        }
    }
}
enum Expr {
    Test(usize),
    Assert(char),
    Seq(Vec<Expr>),
    Alt(Vec<Expr>),
    Repeat(Box<Expr>, usize, Option<usize>),
}

struct Parser {
    input: Vec<char>,
    pos: usize,
    sets: Vec<(bool, Vec<Char>)>,
}
impl Parser {
    fn peek(&self) -> Option<char> {
        self.input.get(self.pos).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn unsupported(pos: usize) -> String {
        format!("Unsupported regular expression at position {pos}")
    }
    fn character(&mut self) -> Result<Char> {
        let pos = self.pos;
        let mut c = self.input[pos];
        self.pos += 1;
        if c == '\\' {
            let Some(escape) = self.peek() else {
                return Err(format!("bad escape (end of pattern) at position {pos}"));
            };
            self.pos += 1;
            c = match escape {
                'w' | 'W' | 's' | 'S' | 'd' | 'D' => return Ok(Char::Category(escape)),
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'f' => '\x0c',
                'v' => '\x0b',
                'b' => '\x08',
                'a' => '\x07',
                '1'..='9' => {
                    return Err(format!(
                        "Unsupported regular expression: backreference at position {pos}"
                    ));
                }
                e if e.is_ascii_alphanumeric() => return Err(Self::unsupported(pos)),
                e => e,
            };
        }
        Ok(Char::Range(c, c))
    }
    fn set(&mut self, negated: bool, members: Vec<Char>) -> Expr {
        self.sets.push((negated, members));
        Expr::Test(self.sets.len() - 1)
    }
    fn class(&mut self, start: usize) -> Result<Expr> {
        let negated = self.eat('^');
        let mut members = vec![];
        while self.peek().is_some() {
            if !members.is_empty() && self.eat(']') {
                return Ok(self.set(negated, members));
            }
            let pos = self.pos;
            let first = self.character()?;
            if self.input.get(self.pos + 1).is_some_and(|&c| c != ']') && self.eat('-') {
                let last = self.character()?;
                if let (Char::Range(a, _), Char::Range(b, _)) = (first, last)
                    && a <= b
                {
                    members.push(Char::Range(a, b));
                } else {
                    let range: String = self.input[pos..self.pos].iter().collect();
                    return Err(format!("bad character range {range} at position {pos}"));
                }
            } else {
                members.push(first);
            }
        }
        Err(format!("unterminated character set at position {start}"))
    }
    fn number(&mut self) -> Option<usize> {
        let start = self.pos;
        let mut n: usize = 0;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            self.pos += 1;
            n = n.saturating_mul(10).saturating_add(d as usize);
        }
        (self.pos > start).then_some(n)
    }
    fn repeat(&mut self) -> Result<Option<(usize, Option<usize>)>> {
        let pos = self.pos;
        if self.eat('*') {
            return Ok(Some((0, None)));
        }
        if self.eat('+') {
            return Ok(Some((1, None)));
        }
        if self.eat('?') {
            return Ok(Some((0, Some(1))));
        }
        if !self.eat('{') {
            return Ok(None);
        }
        let min = self.number();
        let comma = self.eat(',');
        let max = if comma { self.number() } else { min };
        if (!comma && min.is_none()) || !self.eat('}') {
            self.pos = pos; // A bare brace is literal in Python.
            return Ok(None);
        }
        let min = min.unwrap_or(0);
        if max.is_some_and(|n| n < min) {
            return Err(format!(
                "min repeat greater than max repeat at position {}",
                pos + 1
            ));
        }
        if min > MAX || max.is_some_and(|n| n > MAX) {
            return Err(LIMIT.into());
        }
        Ok(Some((min, max)))
    }
    fn expression(&mut self, depth: usize) -> Result<Expr> {
        if depth > 48 {
            return Err(LIMIT.into());
        }
        let mut alternatives = vec![];
        loop {
            let mut seq = vec![];
            while let Some(c) = self.peek() {
                let pos = self.pos;
                if c == ')' || c == '|' {
                    break;
                }
                if self.repeat()?.is_some() {
                    return Err(format!("nothing to repeat at position {pos}"));
                }
                let mut atom = if self.eat('(') {
                    if self.eat('?') && !self.eat(':') {
                        let kind = match &self.input[self.pos..] {
                            ['=' | '!', ..] => "lookahead",
                            ['<', '=' | '!', ..] => "lookbehind",
                            ['P', '=', ..] => "backreference",
                            ['P', '<', ..] => "named capture (named backreferences unsupported)",
                            _ => return Err(Self::unsupported(pos)),
                        };
                        return Err(format!(
                            "Unsupported regular expression: {kind} at position {pos}"
                        ));
                    }
                    let group = self.expression(depth + 1)?;
                    if !self.eat(')') {
                        return Err(format!(
                            "missing ), unterminated subpattern at position {pos}"
                        ));
                    }
                    group
                } else if self.eat('[') {
                    self.class(pos)?
                } else if self.eat('.') {
                    self.set(true, vec![])
                } else if self.eat('^') || self.eat('$') {
                    Expr::Assert(c)
                } else if c == '\\'
                    && matches!(self.input.get(pos + 1), Some('b' | 'B' | 'A' | 'Z'))
                {
                    self.pos += 2;
                    Expr::Assert(self.input[pos + 1])
                } else {
                    let ch = self.character()?;
                    self.set(false, vec![ch])
                };
                let at = self.pos;
                if let Some((min, max)) = self.repeat()? {
                    if matches!(atom, Expr::Assert(_)) {
                        return Err(format!("nothing to repeat at position {at}"));
                    }
                    atom = Expr::Repeat(Box::new(atom), min, max);
                    if self.peek() == Some('+') {
                        return Err(Self::unsupported(self.pos));
                    }
                    self.eat('?'); // lazy
                    let pos = self.pos;
                    if self.repeat()?.is_some() {
                        return Err(format!("multiple repeat at position {pos}"));
                    }
                }
                seq.push(atom);
            }
            alternatives.push(Expr::Seq(seq));
            if !self.eat('|') {
                break;
            }
        }
        Ok(Expr::Alt(alternatives))
    }
}
#[derive(Clone, Copy)]
enum State {
    Accept,
    Test(usize, usize),
    Assert(char, usize),
    Split(usize, usize),
}
// Compile backwards from the accepting state. Charge every expansion,
// including repeated empty groups that would otherwise emit no states.
fn compile(
    expr: &Expr,
    mut next: usize,
    states: &mut Vec<State>,
    budget: &mut usize,
) -> Result<usize> {
    *budget = budget.checked_sub(1).ok_or(LIMIT)?;
    match expr {
        Expr::Test(set) => states.push(State::Test(*set, next)),
        Expr::Assert(c) => states.push(State::Assert(*c, next)),
        Expr::Seq(items) => {
            for item in items.iter().rev() {
                next = compile(item, next, states, budget)?;
            }
            return Ok(next);
        }
        Expr::Alt(items) => {
            let mut start = compile(&items[0], next, states, budget)?;
            for item in &items[1..] {
                let branch = compile(item, next, states, budget)?;
                states.push(State::Split(start, branch));
                start = states.len() - 1;
            }
            return Ok(start);
        }
        Expr::Repeat(item, min, max) => {
            if let Some(max) = max {
                for _ in *min..*max {
                    let branch = compile(item, next, states, budget)?;
                    states.push(State::Split(branch, next));
                    next = states.len() - 1;
                }
            } else {
                let split = states.len();
                states.push(State::Accept);
                let branch = compile(item, split, states, budget)?;
                states[split] = State::Split(branch, next);
                next = split;
            }
            for _ in 0..*min {
                next = compile(item, next, states, budget)?;
            }
            return Ok(next);
        }
    }
    Ok(states.len() - 1)
}

pub(super) struct Regex {
    sets: Vec<(bool, Vec<Char>)>,
    states: Vec<State>,
    start: usize,
    insensitive: bool,
}
impl Regex {
    pub(super) fn new(pattern: &str, insensitive: bool) -> Result<Self> {
        if pattern.len() > MAX {
            return Err(LIMIT.into());
        }
        let mut parser = Parser {
            input: pattern.chars().collect(),
            pos: if pattern.starts_with("(?i)") { 4 } else { 0 },
            sets: vec![],
        };
        let insensitive = insensitive || parser.pos != 0;
        let expr = parser.expression(0)?;
        if parser.peek().is_some() {
            return Err(format!("unbalanced parenthesis at position {}", parser.pos));
        }
        let mut states = vec![State::Accept];
        let mut budget = MAX;
        let start = compile(&expr, 0, &mut states, &mut budget)?;
        Ok(Self {
            sets: parser.sets,
            states,
            start,
            insensitive,
        })
    }
    // One state set per file. Limit the total number of visited instructions
    // and class members across all its lines, including empty lines.
    pub(super) fn scanner<'a>(
        &'a self,
        abort: &'a dyn Fn() -> bool,
    ) -> impl FnMut(&str, bool) -> Result<bool> + 'a {
        let mut seen = vec![0; self.states.len()];
        let (mut current, mut next) = (vec![], vec![]);
        let mut generation = 0;
        let mut budget: usize = 64 * 1024 * 1024;
        let mut last_poll = budget;
        let mut previous_word = false;
        let mut at_start = true;
        let mut hit = false;
        // Preserve active states between read fragments. Only a real line
        // boundary emits the sentinel used by end and word assertions.
        move |part, end| {
            if !hit {
                'positions: for c in part.chars().map(Some).chain(end.then_some(None)) {
                    generation += 1;
                    if generation % 256 == 0 {
                        check(abort)?
                    }
                    let is_word = c.is_some_and(word);
                    current.push(self.start); // re.search can begin anywhere
                    while let Some(i) = current.pop() {
                        if seen[i] == generation {
                            continue;
                        }
                        seen[i] = generation; // One visit per position, even with nested empty repeats.
                        // A single position may fan out into thousands of
                        // character classes. Keep cancellation responsive there too.
                        if last_poll - budget >= 8192 {
                            check(abort)?;
                            last_poll = budget;
                        }
                        budget = budget.checked_sub(1).ok_or(LIMIT)?;
                        match self.states[i] {
                            State::Accept => {
                                hit = true;
                                break 'positions;
                            }
                            State::Split(a, b) => current.extend([a, b]),
                            State::Assert(k, to) => {
                                let pass = match k {
                                    '^' | 'A' => at_start,
                                    '$' | 'Z' => c.is_none(),
                                    'b' => previous_word != is_word,
                                    'B' => previous_word == is_word && (!at_start || c.is_some()),
                                    _ => unreachable!(),
                                };
                                if pass {
                                    current.push(to)
                                }
                            }
                            State::Test(set, to) => {
                                if let Some(c) = c {
                                    let (negated, members) = &self.sets[set];
                                    budget = budget.checked_sub(members.len()).ok_or(LIMIT)?;
                                    if *negated
                                        != members.iter().any(|m| m.matches(c, self.insensitive))
                                    {
                                        next.push(to)
                                    }
                                }
                            }
                        }
                    }
                    at_start = false;
                    previous_word = is_word;
                    std::mem::swap(&mut current, &mut next);
                }
            }
            let found = hit;
            if end {
                current.clear();
                next.clear();
                previous_word = false;
                at_start = true;
                hit = false;
            }
            Ok(found)
        }
    }
}

#[test]
fn a_short_line_can_cancel_before_exhausting_the_work_budget() {
    let pattern = format!("[^{}]{{0,1000}}b", "b".repeat(3000));
    let regex = Regex::new(&pattern, false).unwrap();
    let mut scan = regex.scanner(&|| true);
    assert_eq!(scan(&"a".repeat(32), true), Err("Operation aborted".into()));
}
