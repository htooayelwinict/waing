//! Ordered declaration checks for the pinned Draft 2020-12 metaschema.
//!
//! The adjacent data is the ordered schema and seven referenced vocabularies
//! from Python jsonschema-specifications 2025.9.1, as registered by jsonschema
//! 4.26.0. The two URI formats in those schemas have no checker in the pinned
//! Waing environment. Regex format checks use the native Python-compatible
//! compiler and keep its typed outcomes.
//!
//! Metaschema data license from jsonschema-specifications:
//!
//! Copyright (c) 2022 Julian Berman
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in
//! all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
//! THE SOFTWARE.

use super::super::{DEPTH, Value, equal, is_type, number, repr, string_repr};
use super::{DeclarationError, Patterns, python_regex::RegexError};
use serde_json::{Map, map};
use std::collections::HashSet;
use std::slice;
use std::sync::LazyLock;

static METASCHEMAS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("draft2020-metaschema.json"))
        .expect("bundled Draft 2020-12 metaschema")
});

pub(super) fn declaration_error(patterns: &Patterns, schema: &Value) -> Option<DeclarationError> {
    let evaluator = Evaluator { patterns };
    match evaluator.evaluate(schema) {
        Ok(()) => None,
        Err(AdmissionError::Ordinary(reason)) => Some(DeclarationError::InvalidSchema(reason)),
        Err(AdmissionError::DepthLimit) => Some(DeclarationError::InvalidSchema(format!(
            "declaration depth exceeds {DEPTH}"
        ))),
        Err(AdmissionError::Regex(error)) => Some(error),
    }
}

#[derive(Clone, Copy)]
struct Rule {
    document: &'static Value,
    value: &'static Value,
}

impl Rule {
    fn root() -> Self {
        let document = &METASCHEMAS["schema"];
        Self {
            document,
            value: document,
        }
    }

    fn child(self, value: &'static Value) -> Self {
        Self { value, ..self }
    }

    fn reference(self, reference: &str) -> Self {
        let (resource, pointer) = reference.split_once('#').unwrap_or((reference, ""));
        let document = if resource.is_empty() {
            self.document
        } else {
            METASCHEMAS
                .get(resource)
                .expect("bundled metaschema vocabulary")
        };
        let value = document
            .pointer(pointer)
            .expect("bundled metaschema reference");
        Self { document, value }
    }
}

// Only a fully evaluated alternative can satisfy anyOf. Ordinary failures
// mark its result while allowing typed regex and depth errors to escape.
enum Ordinary {
    Stop,
    Collect { invalid: bool },
}

impl Ordinary {
    fn reject(&mut self, message: impl FnOnce() -> String) -> Evaluation<()> {
        match self {
            Self::Stop => Err(AdmissionError::Ordinary(message())),
            Self::Collect { invalid } => {
                *invalid = true;
                Ok(())
            }
        }
    }
}

enum AdmissionError {
    Ordinary(String),
    DepthLimit,
    Regex(DeclarationError),
}

type Evaluation<T> = Result<T, AdmissionError>;

#[derive(Clone, Copy)]
enum Input<'a> {
    Value(&'a Value),
    PropertyName(&'a str),
}

impl<'a> Input<'a> {
    fn value(self) -> Option<&'a Value> {
        match self {
            Self::Value(value) => Some(value),
            Self::PropertyName(_) => None,
        }
    }

    fn text(self) -> Option<&'a str> {
        match self {
            Self::Value(value) => value.as_str(),
            Self::PropertyName(key) => Some(key),
        }
    }

    fn repr(self) -> String {
        match self {
            Self::Value(value) => repr(value),
            Self::PropertyName(key) => string_repr(key),
        }
    }

    fn is_type(self, kind: &str) -> bool {
        match self {
            Self::Value(value) => is_type(value, kind),
            Self::PropertyName(_) => kind == "string",
        }
    }

    fn equals(self, choice: &Value) -> bool {
        match self {
            Self::Value(value) => equal(value, choice),
            Self::PropertyName(key) => choice.as_str() == Some(key),
        }
    }
}

#[derive(Clone, Copy)]
struct Check<'a> {
    rule: Rule,
    input: Input<'a>,
    depth: usize,
}

impl<'a> Check<'a> {
    fn child(self, constraint: &'static Value) -> Self {
        Self {
            rule: self.rule.child(constraint),
            ..self
        }
    }
}

// Each frame retains an iterator at its current position. Even a broad map
// schedules just one child at a time, in the order of the pinned evaluator.
enum Frame<'a> {
    Check(Check<'a>),
    Keywords(Check<'a>, map::Iter<'static>),
    Children(Check<'a>, Children<'a>),
    Alternative {
        check: Check<'a>,
        remaining: slice::Iter<'static, Value>,
        outer: Ordinary,
    },
}

enum Children<'a> {
    Rules(slice::Iter<'static, Value>),
    Properties {
        rules: map::Iter<'static>,
        fields: &'a Map<String, Value>,
    },
    Additional(map::Values<'a>),
    Names(map::Keys<'a>),
    Items(slice::Iter<'a, Value>),
}

impl<'a> Children<'a> {
    fn next(&mut self, check: Check<'a>) -> Option<Check<'a>> {
        let input = match self {
            Self::Rules(rules) => return rules.next().map(|rule| check.child(rule)),
            Self::Properties { rules, fields } => {
                let fields = *fields;
                return rules.find_map(|(key, rule)| {
                    fields.get(key).map(|value| Check {
                        input: Input::Value(value),
                        ..check.child(rule)
                    })
                });
            }
            Self::Additional(values) => Input::Value(values.next()?),
            Self::Items(values) => Input::Value(values.next()?),
            Self::Names(names) => Input::PropertyName(names.next()?),
        };
        Some(Check { input, ..check })
    }
}

struct Evaluator<'a> {
    patterns: &'a Patterns,
}

impl Evaluator<'_> {
    fn evaluate(&self, schema: &Value) -> Evaluation<()> {
        let mut frames = vec![Frame::Check(Check {
            rule: Rule::root(),
            input: Input::Value(schema),
            depth: 0,
        })];
        let mut ordinary = Ordinary::Stop;
        while let Some(frame) = frames.pop() {
            match frame {
                Frame::Check(check) => {
                    if let Some(keywords) = check.rule.value.as_object() {
                        frames.push(Frame::Keywords(check, keywords.iter()));
                    } else if check.rule.value == &Value::Bool(false) {
                        ordinary.reject(|| {
                            format!("False schema does not allow {}", check.input.repr())
                        })?;
                    }
                }
                Frame::Keywords(check, mut keywords) => {
                    if let Some((keyword, constraint)) = keywords.next() {
                        frames.push(Frame::Keywords(check, keywords));
                        self.keyword(check, keyword, constraint, &mut frames, &mut ordinary)?;
                    }
                }
                Frame::Children(check, mut children) => {
                    if let Some(child) = children.next(check) {
                        frames.push(Frame::Children(check, children));
                        frames.push(Frame::Check(child));
                    }
                }
                Frame::Alternative {
                    check,
                    remaining,
                    outer,
                } => {
                    let Ordinary::Collect { invalid } = std::mem::replace(&mut ordinary, outer)
                    else {
                        unreachable!("alternative must collect ordinary failures");
                    };
                    if invalid {
                        Self::alternative(check, remaining, &mut frames, &mut ordinary)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn keyword<'a>(
        &self,
        check: Check<'a>,
        keyword: &str,
        constraint: &'static Value,
        frames: &mut Vec<Frame<'a>>,
        ordinary: &mut Ordinary,
    ) -> Evaluation<()> {
        let input = check.input;
        let value = input.value();
        let child = check.child(constraint);
        match keyword {
            "$ref" => {
                let reference = constraint.as_str().expect("bundled metaschema reference");
                frames.push(Frame::Check(Check {
                    rule: check.rule.reference(reference),
                    ..check
                }));
            }
            "$dynamicRef" => {
                assert_eq!(constraint.as_str(), Some("#meta"));
                // Only objects can take another dynamic edge through the
                // pinned root. At the ceiling, fully evaluate terminal
                // types so a legacy array can still reach its array rule.
                let depth = if check.depth == DEPTH {
                    if value.is_some_and(Value::is_object) {
                        return Err(AdmissionError::DepthLimit);
                    }
                    DEPTH
                } else {
                    check.depth + 1
                };
                frames.push(Frame::Check(Check {
                    rule: Rule::root(),
                    depth,
                    ..check
                }));
            }
            "allOf" => {
                let rules = constraint.as_array().expect("bundled allOf");
                frames.push(Frame::Children(child, Children::Rules(rules.iter())));
            }
            "anyOf" => {
                let rules = constraint.as_array().expect("bundled anyOf");
                Self::alternative(child, rules.iter(), frames, ordinary)?;
            }
            "type" => type_check(constraint, input, ordinary)?,
            "properties" => {
                if let Some(fields) = value.and_then(Value::as_object) {
                    let rules = constraint.as_object().expect("bundled properties").iter();
                    frames.push(Frame::Children(
                        child,
                        Children::Properties { rules, fields },
                    ));
                }
            }
            "additionalProperties" => {
                // The pinned additionalProperties rules apply to every entry.
                debug_assert!(check.rule.value.get("properties").is_none());
                debug_assert!(check.rule.value.get("patternProperties").is_none());
                if let Some(fields) = value.and_then(Value::as_object) {
                    frames.push(Frame::Children(
                        child,
                        Children::Additional(fields.values()),
                    ));
                }
            }
            "propertyNames" => {
                if let Some(fields) = value.and_then(Value::as_object) {
                    frames.push(Frame::Children(child, Children::Names(fields.keys())));
                }
            }
            "items" => {
                if let Some(items) = value.and_then(Value::as_array) {
                    frames.push(Frame::Children(child, Children::Items(items.iter())));
                }
            }
            "minItems" => {
                let minimum = constraint.as_u64().expect("bundled minItems");
                if value
                    .and_then(Value::as_array)
                    .is_some_and(|items| (items.len() as u64) < minimum)
                {
                    let description = if minimum == 1 {
                        "should be non-empty"
                    } else {
                        "is too short"
                    };
                    ordinary.reject(|| format!("{} {description}", input.repr()))?;
                }
            }
            "uniqueItems" => {
                // Each bundled uniqueItems rule also checks element types.
                if constraint == &Value::Bool(true) && value.is_some_and(duplicate_strings) {
                    ordinary.reject(|| format!("{} has non-unique elements", input.repr()))?;
                }
            }
            "enum" => {
                if !constraint
                    .as_array()
                    .expect("bundled enum")
                    .iter()
                    .any(|choice| input.equals(choice))
                {
                    ordinary.reject(|| {
                        format!("{} is not one of {}", input.repr(), repr(constraint))
                    })?;
                }
            }
            "minimum" | "exclusiveMinimum" => {
                let minimum = number(constraint).expect("bundled numeric limit");
                let exclusive = keyword == "exclusiveMinimum";
                if value
                    .and_then(number)
                    .is_some_and(|value| value < minimum || (exclusive && value == minimum))
                {
                    let relation = if exclusive {
                        "less than or equal to"
                    } else {
                        "less than"
                    };
                    ordinary.reject(|| {
                        format!(
                            "{} is {relation} the minimum of {}",
                            input.repr(),
                            repr(constraint)
                        )
                    })?;
                }
            }
            "pattern" => {
                if let Some(text) = input.text() {
                    let pattern = constraint.as_str().expect("bundled pattern");
                    self.regex(pattern, Some(text), ordinary)?;
                }
            }
            "format" => match constraint.as_str().expect("bundled format") {
                "regex" => {
                    if let Some(pattern) = input.text() {
                        self.regex(pattern, None, ordinary)?;
                    }
                }
                "uri" | "uri-reference" => {}
                format => unreachable!("unexpected bundled format {format}"),
            },
            "$schema" | "$id" | "$defs" | "$vocabulary" | "$dynamicAnchor" | "$comment"
            | "title" | "default" | "deprecated" => {}
            other => unreachable!("unexpected bundled metaschema keyword {other}"),
        }
        Ok(())
    }

    fn alternative<'a>(
        check: Check<'a>,
        mut remaining: slice::Iter<'static, Value>,
        frames: &mut Vec<Frame<'a>>,
        ordinary: &mut Ordinary,
    ) -> Evaluation<()> {
        if let Some(rule) = remaining.next() {
            let outer = std::mem::replace(ordinary, Ordinary::Collect { invalid: false });
            frames.push(Frame::Alternative {
                check,
                remaining,
                outer,
            });
            frames.push(Frame::Check(check.child(rule)));
            Ok(())
        } else {
            ordinary.reject(|| {
                format!(
                    "{} is not valid under any of the given schemas",
                    check.input.repr()
                )
            })
        }
    }

    // A search applies a fixed metaschema pattern to the input. A format
    // check only compiles the declared regex.
    fn regex(&self, pattern: &str, text: Option<&str>, ordinary: &mut Ordinary) -> Evaluation<()> {
        let result = self.patterns.with_compiled(pattern, |compiled| {
            let compiled = compiled?;
            match text {
                Some(text) => compiled.search(text),
                None => Ok(true),
            }
        });
        match result {
            Ok(true) => Ok(()),
            Ok(false) => ordinary.reject(|| {
                format!(
                    "{} does not match {}",
                    string_repr(text.expect("a regex search had input")),
                    string_repr(pattern),
                )
            }),
            Err(RegexError::Invalid) => {
                ordinary.reject(|| format!("{} is not a 'regex'", string_repr(pattern)))
            }
            Err(error @ RegexError::IncompatibleGlobalEncodings) => Err(AdmissionError::Regex(
                DeclarationError::IncompatibleGlobalEncodings(error.to_string()),
            )),
            Err(error @ RegexError::Limit) => {
                let operation = if text.is_some() {
                    "search tool schema"
                } else {
                    "compile"
                };
                Err(AdmissionError::Regex(DeclarationError::InvalidSchema(
                    format!(
                        "could not {operation} regex {}: {error}",
                        string_repr(pattern)
                    ),
                )))
            }
        }
    }
}

fn type_check(constraint: &Value, input: Input<'_>, ordinary: &mut Ordinary) -> Evaluation<()> {
    if let Some(kind) = constraint.as_str() {
        if !input.is_type(kind) {
            return ordinary
                .reject(|| format!("{} is not of type {}", input.repr(), repr(constraint)));
        }
    } else {
        let kinds = constraint.as_array().expect("bundled type list");
        if !kinds
            .iter()
            .any(|kind| input.is_type(kind.as_str().expect("bundled type name")))
        {
            return ordinary.reject(|| {
                let names: Vec<_> = kinds.iter().map(repr).collect();
                format!("{} is not of type {}", input.repr(), names.join(", "))
            });
        }
    }
    Ok(())
}

fn duplicate_strings(instance: &Value) -> bool {
    let Some(items) = instance.as_array() else {
        return false;
    };
    let mut seen = HashSet::new();
    items
        .iter()
        .filter_map(Value::as_str)
        .any(|item| !seen.insert(item))
}
