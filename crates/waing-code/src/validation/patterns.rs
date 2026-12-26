use super::{DEPTH, Value, repr, string_repr};
use jsonschema::Draft;
use std::{cell::RefCell, collections::HashMap};

mod draft2020;
mod python_regex;
use python_regex::{Regex, RegexError};

pub(super) enum DeclarationError {
    InvalidSchema(String),
    IncompatibleGlobalEncodings(String),
}

enum DeclarationIssue<'a> {
    Pattern(&'a str, RegexError),
    AnyOf(&'a Value),
}

#[derive(Clone, Copy)]
enum DeclarationWalk {
    Metaschema,
    NativeAdmission,
    AnyOf { conflicts_only: bool },
}

/// Compiled patterns are shared between coercion's branch checks and the final validation.
#[derive(Default)]
pub(super) struct Patterns {
    compiled: RefCell<HashMap<String, Result<Regex, RegexError>>>,
    match_error: RefCell<Option<String>>,
}

impl Patterns {
    fn with_compiled<T>(
        &self,
        pattern: &str,
        use_compiled: impl FnOnce(Result<&Regex, RegexError>) -> T,
    ) -> T {
        let mut compiled = self.compiled.borrow_mut();
        let regex = compiled
            .entry(pattern.to_owned())
            .or_insert_with(|| Regex::new(pattern));
        use_compiled(regex.as_ref().map_err(|error| *error))
    }

    pub(super) fn search(&self, pattern: &str, value: &Value) -> bool {
        let result = self.with_compiled(pattern, |compiled| {
            compiled?.search(value.as_str().expect("pattern search takes a string"))
        });
        match result {
            Ok(matched) => matched,
            Err(problem) => {
                self.match_error.borrow_mut().get_or_insert_with(|| {
                    format!(
                        "could not search tool schema regex {}: {problem}",
                        string_repr(pattern)
                    )
                });
                false
            }
        }
    }

    pub(super) fn match_error(self) -> Option<String> {
        self.match_error.into_inner()
    }

    /// Inspect the schema even when the instance has no value at a pattern's
    /// location, as the Python metaschema does. Literal data is never walked.
    pub(super) fn declaration_error(&self, schema: &Value) -> Option<DeclarationError> {
        let draft = declaration_draft(schema);
        if draft == Draft::Draft202012 {
            return draft2020::declaration_error(self, schema);
        }
        self.invalid_pattern(schema, draft, 0, DeclarationWalk::Metaschema)
            // Preserve native admission checks for declaration locations
            // that the selected metaschema does not visit.
            .or_else(|| self.invalid_pattern(schema, draft, 0, DeclarationWalk::NativeAdmission))
            .map(|issue| match issue {
                DeclarationIssue::AnyOf(value) => DeclarationError::InvalidSchema(format!(
                    "{} is not valid under any of the given schemas",
                    repr(value)
                )),
                DeclarationIssue::Pattern(pattern, RegexError::Invalid) => {
                    DeclarationError::InvalidSchema(format!(
                        "{} is not a 'regex'",
                        string_repr(pattern)
                    ))
                }
                DeclarationIssue::Pattern(_, error @ RegexError::IncompatibleGlobalEncodings) => {
                    DeclarationError::IncompatibleGlobalEncodings(error.to_string())
                }
                DeclarationIssue::Pattern(pattern, error @ RegexError::Limit) => {
                    DeclarationError::InvalidSchema(format!(
                        "could not compile regex {}: {error}",
                        string_repr(pattern)
                    ))
                }
            })
    }

    fn invalid_pattern<'a>(
        &self,
        schema: &'a Value,
        draft: Draft,
        depth: usize,
        walk: DeclarationWalk,
    ) -> Option<DeclarationIssue<'a>> {
        if depth > DEPTH {
            return None;
        }
        let schema = schema.as_object()?;
        let metaschema = !matches!(walk, DeclarationWalk::NativeAdmission);
        let conflicts_only = matches!(
            walk,
            DeclarationWalk::AnyOf {
                conflicts_only: true
            }
        );
        let draft7_any_of = draft == Draft::Draft7 && matches!(walk, DeclarationWalk::Metaschema);
        let inspect =
            |schema: &'a Value, walk| self.invalid_pattern(schema, draft, depth + 1, walk);
        let nested = |schema| inspect(schema, walk);
        let invalid = |pattern: &'a str| {
            self.with_compiled(pattern, |compiled| compiled.err())
                .filter(|error| {
                    !conflicts_only || matches!(error, RegexError::IncompatibleGlobalEncodings)
                })
                .map(|error| DeclarationIssue::Pattern(pattern, error))
        };
        let check = |keyword: &str, value: &'a Value| match keyword {
            "pattern" => value.as_str().and_then(invalid),
            "patternProperties" => {
                let fields = value.as_object()?;
                if metaschema {
                    // additionalProperties visits all child schemas before
                    // propertyNames checks the regex keys.
                    fields.values().find_map(nested).or_else(|| {
                        if draft == Draft::Draft4 {
                            None
                        } else {
                            fields.keys().find_map(|pattern| invalid(pattern))
                        }
                    })
                } else {
                    fields.iter().find_map(|(pattern, subschema)| {
                        invalid(pattern).or_else(|| nested(subschema))
                    })
                }
            }
            "dependencies" if draft7_any_of => value
                .as_object()?
                .values()
                .find_map(|dependency| any_of_error(dependency, |walk| inspect(dependency, walk))),
            "properties" | "dependentSchemas" | "$defs" | "definitions" | "dependencies" => {
                value.as_object()?.values().find_map(nested)
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                value.as_array()?.iter().find_map(nested)
            }
            "items" if draft7_any_of => any_of_error(value, |walk| match value {
                Value::Array(items) => items.iter().find_map(|item| inspect(item, walk)),
                _ => inspect(value, walk),
            }),
            "items" if value.is_array() => {
                if !metaschema || has_legacy_items(draft) {
                    value.as_array()?.iter().find_map(nested)
                } else {
                    None
                }
            }
            "additionalItems" if !has_legacy_items(draft) => None,
            "propertyNames" | "contains" if metaschema && draft == Draft::Draft4 => None,
            "if" | "then" | "else"
                if metaschema && matches!(draft, Draft::Draft4 | Draft::Draft6) =>
            {
                None
            }
            "items"
            | "additionalItems"
            | "additionalProperties"
            | "propertyNames"
            | "contains"
            | "not"
            | "if"
            | "then"
            | "else"
            | "unevaluatedItems"
            | "unevaluatedProperties"
            | "contentSchema" => nested(value),
            _ => None,
        };
        if metaschema {
            declaration_order(draft)
                .iter()
                .find_map(|&keyword| check(keyword, schema.get(keyword)?))
        } else {
            schema
                .iter()
                .find_map(|(keyword, value)| check(keyword, value))
        }
    }
}

fn any_of_error<'a>(
    value: &'a Value,
    inspect: impl Fn(DeclarationWalk) -> Option<DeclarationIssue<'a>>,
) -> Option<DeclarationIssue<'a>> {
    let issue = inspect(DeclarationWalk::AnyOf {
        conflicts_only: false,
    })?;
    match issue {
        // Python collects errors throughout the alternative before constructing
        // the aggregate. A flag ValueError can escape that collection.
        DeclarationIssue::Pattern(_, RegexError::Invalid) | DeclarationIssue::AnyOf(_) => {
            inspect(DeclarationWalk::AnyOf {
                conflicts_only: true,
            })
            .or(Some(DeclarationIssue::AnyOf(value)))
        }
        _ => Some(issue),
    }
}

fn declaration_draft(schema: &Value) -> Draft {
    let Some(uri) = schema.get("$schema").and_then(Value::as_str) else {
        return Draft::default();
    };

    // The pinned Python registry uses urlsplit(...).geturl() as its key.
    // It normalizes the scheme and empty URI components, and keeps the authority's case.
    let uri = uri.trim_start_matches(|c| c <= '\u{20}');
    let stripped;
    let uri = if uri.contains(['\t', '\n', '\r']) {
        stripped = uri.replace(['\t', '\n', '\r'], "");
        stripped.as_str()
    } else {
        uri
    };
    let (uri, fragment) = uri.split_once('#').unwrap_or((uri, ""));
    let (uri, query) = uri.split_once('?').unwrap_or((uri, ""));
    if !fragment.is_empty() || !query.is_empty() {
        return Draft::default();
    }

    let (scheme, path) = uri.split_once(':').unwrap_or_default();
    if scheme.eq_ignore_ascii_case("http") {
        match path {
            "//json-schema.org/draft-04/schema" => Draft::Draft4,
            "//json-schema.org/draft-06/schema" => Draft::Draft6,
            "//json-schema.org/draft-07/schema" => Draft::Draft7,
            _ => Draft::default(),
        }
    } else if scheme.eq_ignore_ascii_case("https")
        && path == "//json-schema.org/draft/2019-09/schema"
    {
        Draft::Draft201909
    } else {
        Draft::default()
    }
}

fn has_legacy_items(draft: Draft) -> bool {
    matches!(
        draft,
        Draft::Draft4 | Draft::Draft6 | Draft::Draft7 | Draft::Draft201909
    )
}

// The regex-bearing positions in jsonschema's metaschema properties order.
// For vocabulary-based drafts, follow the root allOf before compatibility properties.
fn declaration_order(draft: Draft) -> &'static [&'static str] {
    match draft {
        Draft::Draft4 | Draft::Draft6 | Draft::Draft7 => &[
            "pattern",
            "additionalItems",
            "items",
            "contains",
            "additionalProperties",
            "definitions",
            "properties",
            "patternProperties",
            "dependencies",
            "propertyNames",
            "if",
            "then",
            "else",
            "allOf",
            "anyOf",
            "oneOf",
            "not",
        ],
        Draft::Draft201909 => &[
            "$defs",
            "additionalItems",
            "unevaluatedItems",
            "items",
            "contains",
            "additionalProperties",
            "unevaluatedProperties",
            "properties",
            "patternProperties",
            "dependentSchemas",
            "propertyNames",
            "if",
            "then",
            "else",
            "allOf",
            "anyOf",
            "oneOf",
            "not",
            "pattern",
            "contentSchema",
            "definitions",
            "dependencies",
        ],
        _ => unreachable!("Draft 2020-12 admission uses its own evaluator"),
    }
}
