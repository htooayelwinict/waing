//! Tool-schema regexes use CPython 3.13 string semantics.
#[cfg(test)]
mod diagnostic_tests;
mod parser;
mod unicode;

#[derive(Clone, Copy, Debug)]
pub(super) enum RegexError {
    Invalid,
    IncompatibleGlobalEncodings,
    Limit,
}

impl std::fmt::Display for RegexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid regex syntax"),
            Self::IncompatibleGlobalEncodings => {
                f.write_str("ASCII and UNICODE flags are incompatible")
            }
            Self::Limit => f.write_str("regex resource limit exceeded"),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Mode {
    ascii: bool,
    insensitive: bool,
    multiline: bool,
    dot_all: bool,
    verbose: bool,
}

impl Mode {
    fn lower(self, c: char) -> char {
        if !self.insensitive {
            c
        } else if self.ascii {
            c.to_ascii_lowercase()
        } else {
            unicode::lower(c)
        }
    }

    fn word(self, c: char) -> bool {
        c == '_'
            || if self.ascii {
                c.is_ascii_alphanumeric()
            } else {
                unicode::word(c)
            }
    }
}

#[derive(Clone, Copy)]
enum Category {
    Digit,
    Space,
    Word,
}

enum Member {
    Range(u32, u32),
    Category(Category, bool),
}

impl Member {
    fn matches(&self, c: char, mode: Mode) -> bool {
        match *self {
            Self::Range(start, end) => {
                let inside = |ch| (start..=end).contains(&(ch as u32));
                if inside(c) || !mode.insensitive {
                    return inside(c);
                }
                if mode.ascii {
                    return inside(c.to_ascii_lowercase()) || inside(c.to_ascii_uppercase());
                }
                unicode::any_equivalent(c, |value| (start..=end).contains(&value))
            }
            Self::Category(category, negated) => {
                let matches = match category {
                    Category::Digit if mode.ascii => c.is_ascii_digit(),
                    Category::Digit => unicode::digit(c),
                    Category::Space if mode.ascii => matches!(c, ' ' | '\t'..='\r'),
                    Category::Space => unicode::space(c),
                    Category::Word => mode.word(c),
                };
                matches != negated
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Anchor {
    LineStart,
    LineEnd,
    Start,
    End,
    Boundary(bool),
}

impl Anchor {
    fn matches(self, text: &[char], position: usize, mode: Mode) -> bool {
        let previous = position.checked_sub(1).and_then(|i| text.get(i)).copied();
        let next = text.get(position).copied();
        match self {
            Self::LineStart => position == 0 || mode.multiline && previous == Some('\n'),
            Self::LineEnd => {
                next.is_none()
                    || next == Some('\n') && (mode.multiline || position + 1 == text.len())
            }
            Self::Start => position == 0,
            Self::End => next.is_none(),
            Self::Boundary(wanted) => {
                (previous.is_some() || next.is_some())
                    && (previous.is_some_and(|c| mode.word(c))
                        != next.is_some_and(|c| mode.word(c)))
                        == wanted
            }
        }
    }
}

struct Lookbehind(usize);

enum Node {
    Empty,
    Sequence(Vec<Node>),
    Alternatives(Vec<Node>),
    Class(Vec<Member>, bool, Mode),
    Dot(bool),
    Anchor(Anchor, Mode),
    Capture(usize, Box<Node>),
    Reference(usize, Mode, Option<usize>),
    Repeat(Repeat),
    Atomic(Box<Node>),
    Assertion {
        child: Box<Node>,
        positive: bool,
        behind: Option<Lookbehind>,
    },
    Conditional(usize, Box<Node>, Box<Node>),
}

struct Repeat {
    child: Box<Node>,
    min: usize,
    max: Option<usize>,
    greedy: bool,
}

impl Node {
    fn width(&self) -> Option<usize> {
        match self {
            Self::Empty | Self::Anchor(..) | Self::Assertion { .. } => Some(0),
            Self::Class(..) | Self::Dot(_) => Some(1),
            Self::Capture(_, child) | Self::Atomic(child) => child.width(),
            Self::Reference(_, _, width) => *width,
            Self::Sequence(nodes) => nodes
                .iter()
                .try_fold(0usize, |sum, node| sum.checked_add(node.width()?)),
            Self::Alternatives(nodes) => {
                let first = nodes.first()?.width()?;
                nodes
                    .iter()
                    .all(|node| node.width() == Some(first))
                    .then_some(first)
            }
            Self::Repeat(repeat) if repeat.max == Some(0) => Some(0),
            Self::Repeat(repeat) => {
                let width = repeat.child.width()?;
                if width == 0 || repeat.max == Some(repeat.min) {
                    width.checked_mul(repeat.min)
                } else {
                    None
                }
            }
            Self::Conditional(_, yes, no) => {
                let width = yes.width()?;
                (no.width() == Some(width)).then_some(width)
            }
        }
    }

    fn compile_lookbehinds(&self, widths: &mut Vec<usize>) -> Result<(), RegexError> {
        match self {
            Self::Sequence(children) | Self::Alternatives(children) => {
                for child in children {
                    child.compile_lookbehinds(widths)?;
                }
            }
            Self::Capture(_, child) | Self::Atomic(child) => child.compile_lookbehinds(widths)?,
            Self::Repeat(repeat) => repeat.child.compile_lookbehinds(widths)?,
            Self::Assertion { child, behind, .. } => {
                if let Some(behind) = behind {
                    debug_assert_eq!(behind.0, widths.len());
                    widths.push(child.width().ok_or(RegexError::Invalid)?);
                }
                child.compile_lookbehinds(widths)?;
            }
            Self::Conditional(_, yes, no) => {
                yes.compile_lookbehinds(widths)?;
                no.compile_lookbehinds(widths)?;
            }
            Self::Empty
            | Self::Class(..)
            | Self::Dot(_)
            | Self::Anchor(..)
            | Self::Reference(..) => {}
        }
        Ok(())
    }
}

struct Parsed {
    root: Node,
    captures: usize,
    lookbehinds: usize,
}

pub(super) struct Regex {
    root: Node,
    captures: usize,
    lookbehind_widths: Vec<usize>,
}

#[derive(Clone, Copy)]
enum Work<'a> {
    Node(&'a Node),
    Sequence(&'a [Node]),
    Alternatives(&'a [Node]),
    CaptureEnd(usize, usize),
    Repeat(&'a Repeat, usize),
    RepeatEnd(&'a Repeat, usize, usize),
}

#[derive(Clone)]
struct State<'a> {
    position: usize,
    captures: Vec<Option<(usize, usize)>>,
    work: Vec<Work<'a>>,
}

const MAX_INPUT: usize = 256 * 1024;
const MAX_BACKTRACK: usize = 1024;
const MAX_WORK: usize = 512;
const MATCH_STEPS: usize = 1_000_000;

struct Match<'a> {
    text: &'a [char],
    lookbehind_widths: &'a [usize],
    remaining: usize,
}

impl Regex {
    pub(super) fn new(pattern: &str) -> Result<Self, RegexError> {
        let parsed = parser::parse(pattern)?;
        // Like CPython's compiler, validate widths only after parsing,
        // global flag checks and final grammar checks have succeeded.
        let mut lookbehind_widths = Vec::with_capacity(parsed.lookbehinds);
        parsed.root.compile_lookbehinds(&mut lookbehind_widths)?;
        Ok(Self {
            root: parsed.root,
            captures: parsed.captures,
            lookbehind_widths,
        })
    }

    pub(super) fn search(&self, text: &str) -> Result<bool, RegexError> {
        let text: Vec<_> = text.chars().take(MAX_INPUT + 1).collect();
        if text.len() > MAX_INPUT {
            return Err(RegexError::Limit);
        }
        let mut matcher = Match {
            text: &text,
            lookbehind_widths: &self.lookbehind_widths,
            remaining: MATCH_STEPS,
        };
        for start in 0..=text.len() {
            if matcher
                .run(&self.root, start, vec![None; self.captures], None)?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl<'text> Match<'text> {
    fn spend(&mut self, count: usize) -> Result<(), RegexError> {
        self.remaining = self.remaining.checked_sub(count).ok_or(RegexError::Limit)?;
        Ok(())
    }

    fn run<'node>(
        &mut self,
        root: &'node Node,
        position: usize,
        captures: Vec<Option<(usize, usize)>>,
        end: Option<usize>,
    ) -> Result<Option<State<'node>>, RegexError> {
        let mut alternatives = vec![State {
            position,
            captures,
            work: vec![Work::Node(root)],
        }];
        while let Some(mut state) = alternatives.pop() {
            loop {
                self.spend(1)?;
                if state.work.len() > MAX_WORK || alternatives.len() > MAX_BACKTRACK {
                    return Err(RegexError::Limit);
                }
                let Some(work) = state.work.pop() else {
                    if end.is_none_or(|end| end == state.position) {
                        return Ok(Some(state));
                    }
                    break;
                };
                let position = state.position;
                match work {
                    Work::Node(Node::Empty) => {}
                    Work::Node(Node::Sequence(nodes)) => state.work.push(Work::Sequence(nodes)),
                    Work::Node(Node::Alternatives(nodes)) => {
                        state.work.push(Work::Alternatives(nodes));
                    }
                    Work::Sequence(nodes) => {
                        if let Some((head, tail)) = nodes.split_first() {
                            if !tail.is_empty() {
                                state.work.push(Work::Sequence(tail));
                            }
                            state.work.push(Work::Node(head));
                        }
                    }
                    Work::Alternatives(nodes) => {
                        if let Some((head, tail)) = nodes.split_first() {
                            if !tail.is_empty() {
                                self.spend(1 + state.captures.len() + state.work.len())?;
                                let mut alternative = state.clone();
                                alternative.work.push(Work::Alternatives(tail));
                                alternatives.push(alternative);
                            }
                            state.work.push(Work::Node(head));
                        }
                    }
                    Work::Node(Node::Class(members, negated, mode)) => {
                        self.spend(members.len())?;
                        let matches = self.text.get(position).is_some_and(|&c| {
                            members.iter().any(|member| member.matches(c, *mode)) != *negated
                        });
                        if !matches {
                            break;
                        }
                        state.position += 1;
                    }
                    Work::Node(Node::Dot(dot_all)) => {
                        if !self
                            .text
                            .get(position)
                            .is_some_and(|&c| *dot_all || c != '\n')
                        {
                            break;
                        }
                        state.position += 1;
                    }
                    Work::Node(Node::Anchor(anchor, mode)) => {
                        if !anchor.matches(self.text, position, *mode) {
                            break;
                        }
                    }
                    Work::Node(Node::Capture(group, child)) => {
                        state.work.push(Work::CaptureEnd(*group, position));
                        state.work.push(Work::Node(child));
                    }
                    Work::CaptureEnd(group, start) => {
                        state.captures[group] = Some((start, position))
                    }
                    Work::Node(Node::Reference(group, mode, _)) => {
                        let Some((start, stop)) = state.captures[*group] else {
                            break;
                        };
                        let length = stop - start;
                        self.spend(length)?;
                        let Some(next) = self.text.get(position..position + length) else {
                            break;
                        };
                        if !self.text[start..stop]
                            .iter()
                            .zip(next)
                            .all(|(&a, &b)| mode.lower(a) == mode.lower(b))
                        {
                            break;
                        }
                        state.position += length;
                    }
                    Work::Node(Node::Repeat(repeat)) => state.work.push(Work::Repeat(repeat, 0)),
                    Work::Repeat(repeat, count) => {
                        if repeat.max == Some(count) {
                            continue;
                        }
                        if count < repeat.min {
                            state
                                .work
                                .push(Work::RepeatEnd(repeat, count + 1, position));
                            state.work.push(Work::Node(&repeat.child));
                            continue;
                        }
                        self.spend(1 + state.captures.len() + state.work.len())?;
                        let mut more = state.clone();
                        more.work.push(Work::RepeatEnd(repeat, count + 1, position));
                        more.work.push(Work::Node(&repeat.child));
                        if repeat.greedy {
                            alternatives.push(state);
                            state = more;
                        } else {
                            alternatives.push(more);
                        }
                    }
                    Work::RepeatEnd(repeat, count, previous) => {
                        if previous != position || count < repeat.min {
                            state.work.push(Work::Repeat(repeat, count));
                        }
                    }
                    Work::Node(Node::Atomic(child)) => {
                        let Some(matched) = self.run(child, position, state.captures, None)? else {
                            break;
                        };
                        state.position = matched.position;
                        state.captures = matched.captures;
                    }
                    Work::Node(Node::Assertion {
                        child,
                        positive,
                        behind,
                    }) => {
                        let matched = if let Some(behind) = behind {
                            if let Some(start) =
                                position.checked_sub(self.lookbehind_widths[behind.0])
                            {
                                self.run(child, start, state.captures.clone(), Some(position))?
                            } else {
                                None
                            }
                        } else {
                            self.run(child, position, state.captures.clone(), None)?
                        };
                        if matched.is_some() != *positive {
                            break;
                        }
                        if let Some(matched) = matched {
                            state.captures = matched.captures;
                        }
                    }
                    Work::Node(Node::Conditional(group, yes, no)) => {
                        let branch = if state.captures[*group].is_some() {
                            yes
                        } else {
                            no
                        };
                        state.work.push(Work::Node(branch));
                    }
                }
            }
        }
        Ok(None)
    }
}
