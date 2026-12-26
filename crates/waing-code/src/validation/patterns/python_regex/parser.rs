mod named_unicode;

use super::{
    Anchor, Category, Lookbehind, Member, Mode, Node, Parsed, RegexError, Repeat, unicode,
};
use RegexError::{IncompatibleGlobalEncodings, Invalid, Limit};
use std::{collections::HashMap, ops::Range};

const MAX_PATTERN: usize = 8192;
const MAX_DEPTH: usize = 64;
const MAX_CAPTURES: usize = 128;
type Result<T> = std::result::Result<T, RegexError>;

pub(super) fn parse(source: &str) -> Result<Parsed> {
    let chars: Vec<_> = source.chars().take(MAX_PATTERN + 1).collect();
    if chars.len() > MAX_PATTERN {
        return Err(Limit);
    }
    let mut parser = Parser {
        chars,
        position: 0,
        captures: Vec::new(),
        names: HashMap::new(),
        conditionals: Vec::new(),
        lookbehind_start: None,
        lookbehinds: 0,
        global_encodings: GlobalEncodings::default(),
    };
    let root = parser.alternatives(Mode::default(), 0)?;
    // CPython checks the accumulated modes before leftover tokens and forward conditions.
    if parser.global_encodings.ascii && parser.global_encodings.unicode {
        return Err(IncompatibleGlobalEncodings);
    }
    if parser.peek().is_some()
        || parser
            .conditionals
            .iter()
            .any(|&i| i >= parser.captures.len())
    {
        return Err(Invalid);
    }
    Ok(Parsed {
        root,
        captures: parser.captures.len(),
        lookbehinds: parser.lookbehinds,
    })
}

enum Escape {
    Member(Member),
    Anchor(Anchor),
    Reference(usize),
}

struct Capture {
    closed: bool,
    width: Option<usize>,
}

#[derive(Default)]
struct GlobalEncodings {
    ascii: bool,
    unicode: bool,
}

struct Parser {
    chars: Vec<char>,
    position: usize,
    captures: Vec<Capture>,
    names: HashMap<String, usize>,
    conditionals: Vec<usize>,
    lookbehind_start: Option<usize>,
    lookbehinds: usize,
    global_encodings: GlobalEncodings,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.position).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.position += 1;
        Some(c)
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() != Some(expected) {
            return false;
        }
        self.position += 1;
        true
    }

    fn require(&mut self, expected: char) -> Result<()> {
        self.eat(expected).then_some(()).ok_or(Invalid)
    }

    fn skip_verbose(&mut self, mode: Mode) {
        while mode.verbose {
            match self.peek() {
                Some(' ' | '\t'..='\r') => {
                    self.next();
                }
                Some('#') => {
                    while let Some(c) = self.next() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn alternatives(&mut self, mut mode: Mode, depth: usize) -> Result<Node> {
        if depth > MAX_DEPTH {
            return Err(Limit);
        }
        let first = self.sequence(&mut mode, depth, depth == 0)?;
        if !self.eat('|') {
            return Ok(first);
        }
        let mut branches = vec![first];
        loop {
            branches.push(self.sequence(&mut mode, depth, false)?);
            if !self.eat('|') {
                return Ok(Node::Alternatives(branches));
            }
        }
    }

    fn sequence(&mut self, mode: &mut Mode, depth: usize, mut global_flags: bool) -> Result<Node> {
        let mut nodes = Vec::new();
        let mut repeated = false;
        loop {
            self.skip_verbose(*mode);
            if matches!(self.peek(), None | Some(')' | '|')) {
                break;
            }
            if self.quantify_last(&mut nodes, repeated)? {
                repeated = true;
            } else if let Some(node) = self.atom(mode, depth, global_flags)? {
                global_flags = false;
                repeated = false;
                nodes.push(node);
            }
        }
        Ok(match nodes.len() {
            0 => Node::Empty,
            1 => nodes.pop().unwrap(),
            _ => Node::Sequence(nodes),
        })
    }

    fn atom(&mut self, mode: &mut Mode, depth: usize, global_flags: bool) -> Result<Option<Node>> {
        let literal = |c| Node::Class(vec![Member::Range(c, c)], false, *mode);
        let node = match self.next().ok_or(Invalid)? {
            '(' => return self.group(mode, depth + 1, global_flags),
            '[' => self.class(*mode)?,
            '.' => Node::Dot(mode.dot_all),
            '^' => Node::Anchor(Anchor::LineStart, *mode),
            '$' => Node::Anchor(Anchor::LineEnd, *mode),
            '\\' => match self.escape(false)? {
                Escape::Member(member) => Node::Class(vec![member], false, *mode),
                Escape::Anchor(anchor) => Node::Anchor(anchor, *mode),
                Escape::Reference(group) => self.reference(group, *mode)?,
            },
            c => literal(c as u32),
        };
        Ok(Some(node))
    }

    fn group(&mut self, mode: &mut Mode, depth: usize, global_flags: bool) -> Result<Option<Node>> {
        if depth > MAX_DEPTH {
            return Err(Limit);
        }
        let node = if !self.eat('?') {
            self.capture(None, *mode, depth)?
        } else {
            match self.next().ok_or(Invalid)? {
                ':' => Node::Sequence(vec![self.group_body(*mode, depth)?]),
                'P' if self.eat('<') => {
                    let name = self.name_until('>')?;
                    self.capture(Some(name), *mode, depth)?
                }
                'P' if self.eat('=') => {
                    let name = self.name_until(')')?;
                    let index = *self.names.get(&name).ok_or(Invalid)?;
                    self.reference(index, *mode)?
                }
                '#' => {
                    loop {
                        match self.next().ok_or(Invalid)? {
                            ')' => break,
                            '\\' => {
                                self.next().ok_or(Invalid)?;
                            }
                            _ => {}
                        }
                    }
                    return Ok(None);
                }
                '=' => self.assertion(*mode, depth, true, false)?,
                '!' => self.assertion(*mode, depth, false, false)?,
                '<' if self.eat('=') => self.assertion(*mode, depth, true, true)?,
                '<' if self.eat('!') => self.assertion(*mode, depth, false, true)?,
                '>' => Node::Atomic(Box::new(self.group_body(*mode, depth)?)),
                '(' => self.conditional(*mode, depth)?,
                'a' | 'i' | 'L' | 'm' | 's' | 'u' | 'x' | '-' => {
                    self.position -= 1;
                    let (next_mode, scoped) = self.flags(*mode, global_flags)?;
                    if scoped {
                        Node::Sequence(vec![self.group_body(next_mode, depth)?])
                    } else {
                        *mode = next_mode;
                        return Ok(None);
                    }
                }
                _ => return Err(Invalid),
            }
        };
        Ok(Some(node))
    }

    fn group_body(&mut self, mode: Mode, depth: usize) -> Result<Node> {
        let child = self.alternatives(mode, depth)?;
        self.require(')')?;
        Ok(child)
    }

    fn capture(&mut self, name: Option<String>, mode: Mode, depth: usize) -> Result<Node> {
        let group = self.captures.len();
        if group >= MAX_CAPTURES {
            return Err(Limit);
        }
        if let Some(name) = name
            && self.names.insert(name, group).is_some()
        {
            return Err(Invalid);
        }
        self.captures.push(Capture {
            closed: false,
            width: None,
        });
        let child = self.group_body(mode, depth)?;
        self.captures[group] = Capture {
            closed: true,
            width: child.width(),
        };
        Ok(Node::Capture(group, Box::new(child)))
    }

    fn reference(&self, group: usize, mode: Mode) -> Result<Node> {
        let capture = self
            .captures
            .get(group)
            .filter(|capture| capture.closed)
            .ok_or(Invalid)?;
        if self.lookbehind_start.is_some_and(|start| group >= start) {
            return Err(Invalid);
        }
        Ok(Node::Reference(group, mode, capture.width))
    }

    fn assertion(
        &mut self,
        mode: Mode,
        depth: usize,
        positive: bool,
        behind: bool,
    ) -> Result<Node> {
        let enclosing = self.lookbehind_start;
        if behind && enclosing.is_none() {
            self.lookbehind_start = Some(self.captures.len());
        }
        // Allocate in grammar order before parsing nested assertions.
        let behind = behind.then(|| {
            let index = self.lookbehinds;
            self.lookbehinds += 1;
            Lookbehind(index)
        });
        let child = self.group_body(mode, depth)?;
        self.lookbehind_start = enclosing;
        Ok(Node::Assertion {
            child: Box::new(child),
            positive,
            behind,
        })
    }

    fn conditional(&mut self, mut mode: Mode, depth: usize) -> Result<Node> {
        let name = self.until(')')?;
        let group = if name.chars().all(|c| c.is_ascii_digit()) {
            name.parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or(Invalid)?
        } else {
            *self.names.get(&name).ok_or(Invalid)?
        };
        if self
            .lookbehind_start
            .is_some_and(|start| group >= start || !self.captures[group].closed)
        {
            return Err(Invalid);
        }
        self.conditionals.push(group);
        let yes = self.sequence(&mut mode, depth, false)?;
        let no = if self.eat('|') {
            self.sequence(&mut mode, depth, false)?
        } else {
            Node::Empty
        };
        self.require(')')?;
        Ok(Node::Conditional(group, Box::new(yes), Box::new(no)))
    }

    fn until(&mut self, end: char) -> Result<String> {
        let start = self.position;
        while self.next().ok_or(Invalid)? != end {}
        Ok(self.chars[start..self.position - 1].iter().collect())
    }

    fn name_until(&mut self, end: char) -> Result<String> {
        let name = self.until(end)?;
        let mut chars = name.chars();
        if !chars.next().is_some_and(unicode::identifier_start)
            || !chars.all(unicode::identifier_continue)
        {
            return Err(Invalid);
        }
        Ok(name)
    }

    fn flags(&mut self, mut mode: Mode, global_flags: bool) -> Result<(Mode, bool)> {
        let mut enabled = 0u8;
        let mut disabled = 0u8;
        let mut remove = false;
        let mut encoding = None;
        loop {
            let c = self.next().ok_or(Invalid)?;
            let bit = match c {
                'a' | 'u' if !remove => {
                    let ascii = c == 'a';
                    if encoding.is_some_and(|old| old != ascii) {
                        return Err(Invalid);
                    }
                    encoding = Some(ascii);
                    mode.ascii = ascii;
                    continue;
                }
                'i' => 1,
                'm' => 2,
                's' => 4,
                'x' => 8,
                '-' if !remove => {
                    remove = true;
                    continue;
                }
                ':' | ')' => {
                    if remove && (disabled == 0 || c == ')') || enabled & disabled != 0 {
                        return Err(Invalid);
                    }
                    let scoped = c == ':';
                    if !scoped {
                        if !global_flags {
                            return Err(Invalid);
                        }
                        if let Some(ascii) = encoding {
                            self.global_encodings.ascii |= ascii;
                            self.global_encodings.unicode |= !ascii;
                        }
                    }
                    return Ok((mode, scoped));
                }
                _ => return Err(Invalid),
            };
            let flags = if remove { &mut disabled } else { &mut enabled };
            *flags |= bit;
            match bit {
                1 => mode.insensitive = !remove,
                2 => mode.multiline = !remove,
                4 => mode.dot_all = !remove,
                _ => mode.verbose = !remove,
            }
        }
    }

    fn quantify_last(&mut self, nodes: &mut Vec<Node>, repeated: bool) -> Result<bool> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.next();
                (0, None)
            }
            Some('+') => {
                self.next();
                (1, None)
            }
            Some('?') => {
                self.next();
                (0, Some(1))
            }
            Some('{') => {
                let start = self.position;
                self.next();
                let first = self.decimal_digits();
                let second = self.eat(',').then(|| self.decimal_digits());
                if (second.is_none() && first.is_empty()) || !self.eat('}') {
                    self.position = start;
                    return Ok(false);
                }
                let first = self.decimal(first)?;
                let max = match second {
                    Some(digits) => self.decimal(digits)?,
                    None => first,
                };
                (first.unwrap_or(0), max)
            }
            _ => return Ok(false),
        };
        let child = nodes.pop().ok_or(Invalid)?;
        if repeated || matches!(child, Node::Anchor(..)) || max.is_some_and(|max| max < min) {
            return Err(Invalid);
        }
        let greedy = !self.eat('?');
        let possessive = greedy && self.eat('+');
        let mut node = Node::Repeat(Repeat {
            child: Box::new(child),
            min,
            max,
            greedy,
        });
        if possessive {
            node = Node::Atomic(Box::new(node));
        }
        nodes.push(node);
        Ok(true)
    }

    fn decimal_digits(&mut self) -> Range<usize> {
        let start = self.position;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.next();
        }
        start..self.position
    }

    fn decimal(&self, digits: Range<usize>) -> Result<Option<usize>> {
        if digits.is_empty() {
            return Ok(None);
        }
        self.chars[digits]
            .iter()
            .try_fold(0usize, |number, digit| {
                number
                    .checked_mul(10)
                    .and_then(|n| n.checked_add((*digit as u8 - b'0') as usize))
                    .ok_or(Limit)
            })
            .map(Some)
    }

    fn class(&mut self, mode: Mode) -> Result<Node> {
        let negated = self.eat('^');
        let mut members = Vec::new();
        loop {
            let start = self.class_member()?;
            if self.peek() == Some('-') && self.chars.get(self.position + 1) != Some(&']') {
                self.next();
                let end = self.class_member()?;
                match (start, end) {
                    (Member::Range(start, _), Member::Range(end, _)) if start <= end => {
                        members.push(Member::Range(start, end));
                    }
                    _ => return Err(Invalid),
                }
            } else {
                members.push(start);
            }
            if self.eat(']') {
                return Ok(Node::Class(members, negated, mode));
            }
        }
    }

    fn class_member(&mut self) -> Result<Member> {
        match self.next().ok_or(Invalid)? {
            '\\' => match self.escape(true)? {
                Escape::Member(member) => Ok(member),
                _ => Err(Invalid),
            },
            c => Ok(Member::Range(c as u32, c as u32)),
        }
    }

    fn escape(&mut self, in_class: bool) -> Result<Escape> {
        let c = self.next().ok_or(Invalid)?;
        let literal = |c| Ok(Escape::Member(Member::Range(c, c)));
        let category = match c.to_ascii_lowercase() {
            'd' => Some(Category::Digit),
            's' => Some(Category::Space),
            'w' => Some(Category::Word),
            _ => None,
        };
        if let Some(category) = category {
            return Ok(Escape::Member(Member::Category(
                category,
                c.is_ascii_uppercase(),
            )));
        }
        match c {
            'A' if !in_class => Ok(Escape::Anchor(Anchor::Start)),
            'Z' if !in_class => Ok(Escape::Anchor(Anchor::End)),
            'b' | 'B' if !in_class => Ok(Escape::Anchor(Anchor::Boundary(c == 'b'))),
            'b' => literal(8),
            'a' => literal(7),
            'n' => literal(10),
            't' => literal(9),
            'r' => literal(13),
            'f' => literal(12),
            'v' => literal(11),
            'x' | 'u' | 'U' => {
                let width = match c {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut value = 0;
                for _ in 0..width {
                    let digit = self.next().and_then(|c| c.to_digit(16)).ok_or(Invalid)?;
                    value = 16 * value + digit;
                }
                if value > 0x10ffff {
                    return Err(Invalid);
                }
                literal(value)
            }
            'N' => {
                self.require('{')?;
                let name = self.until('}')?;
                literal(named_unicode::lookup(&name).ok_or(Invalid)?)
            }
            '0'..='9' => {
                let is_octal = |c| matches!(c, '0'..='7');
                let three_octal = self
                    .chars
                    .get(self.position..self.position + 2)
                    .is_some_and(|tail| is_octal(c) && tail.iter().copied().all(is_octal));
                if c == '0' || in_class && is_octal(c) || three_octal {
                    let mut value = c.to_digit(8).ok_or(Invalid)?;
                    for _ in 0..2 {
                        let Some(digit) = self.peek().and_then(|c| c.to_digit(8)) else {
                            break;
                        };
                        self.next();
                        value = 8 * value + digit;
                    }
                    if value > 0xff {
                        return Err(Invalid);
                    }
                    literal(value)
                } else if in_class {
                    Err(Invalid)
                } else {
                    let mut number = c.to_digit(10).unwrap();
                    if let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
                        self.next();
                        number = 10 * number + digit;
                    }
                    Ok(Escape::Reference(number as usize - 1))
                }
            }
            c if c.is_ascii_alphabetic() => Err(Invalid),
            c => literal(c as u32),
        }
    }
}
