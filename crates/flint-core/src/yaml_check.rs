//! Inline validation of an object's YAML as it is edited (UP-50): syntax errors with their line
//! and column, then the object checked against its kind's schema from the cluster's OpenAPI v3
//! ([`crate::yaml_schema`]).
//!
//! It is advisory and reads nothing itself: the edit is still reviewed by the server's dry run,
//! which decides. Problems name fields and types, never a value, so a Secret's values stay out.

use std::collections::HashMap;

use serde_json::Value;
use serde_saphyr::granit_parser::{Event, Marker, Parser, Span, StrInput};

use crate::yaml_schema::{Anchor, ObjectSchemas, Seg};

/// How sure a problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The text does not parse: a review will fail.
    Error,
    /// The schema disagrees, or the text parses but is stricter YAML than this check reads
    /// (a duplicate key, a number as a key). The server decides, so a review still runs.
    Warning,
}

/// How deep the text's nodes are indexed; a deeper node is walked over without recursion and
/// underlined at its nearest indexed parent.
const MAX_NESTING: usize = 128;

/// One problem, at a place in the text. Lines and columns count from 0, in characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub line: u32,
    pub start: u32,
    pub end: u32,
    pub severity: Severity,
    pub message: String,
}

/// What the schema was read for, to check an edit's fields against.
#[derive(Debug, Clone)]
pub struct ReadFor {
    pub schemas: std::sync::Arc<ObjectSchemas>,
    pub api_version: String,
    pub kind: String,
}

/// Why a check looked at no fields, or could not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unchecked {
    /// There was no schema to check with.
    NoSchema,
    /// The text does not parse.
    Unparsed,
    /// The text parses, but the deserializer refuses it: a duplicate key, a second document, a
    /// number as a key, or a text past its budget.
    Refused,
    /// The text's `apiVersion` or `kind` is not the one the schema was read for.
    OtherKind,
    /// The document read has no schema for the kind.
    UnknownKind,
    /// The kind's schema says nothing about its fields.
    Untyped,
    /// Some fields are named only by a branch of a `oneOf`, and were not checked.
    SomeFields,
}

/// A check's problems, and why fields were not checked if they were not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub problems: Vec<Problem>,
    pub unchecked: Option<Unchecked>,
}

impl Checked {
    fn unchecked(problems: Vec<Problem>, why: Unchecked) -> Self {
        Checked {
            problems,
            unchecked: Some(why),
        }
    }
}

/// The stack a check runs on. Deserializing a deeply nested object recurses per level (up to the
/// deserializer's depth budget of 64, at tens of KiB a level in a debug build), more than a
/// background pool thread's 512 KiB holds.
pub const STACK_BYTES: usize = 16 * 1024 * 1024;

/// [`check_read`] of the text `text` makes, both on a thread of its own with [`STACK_BYTES`] of
/// stack, so neither the caller's thread nor its stack carry the work. No problems, and no
/// fields checked, if the thread cannot start: the check is advisory.
pub fn check_on_own_thread(
    text: impl FnOnce() -> String + Send + 'static,
    read: Option<ReadFor>,
) -> impl Future<Output = Checked> + Send + 'static {
    let (tx, rx) = futures::channel::oneshot::channel();
    let started = std::thread::Builder::new()
        .name("yaml-check".to_owned())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            // A receiver dropped meanwhile (the text changed again) just discards the answer.
            let _ = tx.send(check_read(&text(), read.as_ref()));
        });
    if let Err(why) = &started {
        tracing::debug!("cannot start the YAML check: {why}");
    }
    async move {
        rx.await
            .unwrap_or_else(|_| Checked::unchecked(Vec::new(), Unchecked::NoSchema))
    }
}

/// The problems in `yaml`, earliest first: its first syntax error, or else what `schemas` find
/// in the object. With no schema (the cluster's could not be read, or the object's kind is not in
/// it) only the syntax is checked.
pub fn check(yaml: &str, schemas: Option<&ObjectSchemas>) -> Vec<Problem> {
    inspect(yaml, schemas, None).problems
}

/// [`check`] against the schema read for one kind, saying when fields were not checked: a text
/// that names another `apiVersion` or `kind` is not checked against that schema.
pub fn check_read(yaml: &str, read: Option<&ReadFor>) -> Checked {
    let of = read.map(|read| (read.api_version.as_str(), read.kind.as_str()));
    inspect(yaml, read.map(|read| &*read.schemas), of)
}

fn inspect(yaml: &str, schemas: Option<&ObjectSchemas>, of: Option<(&str, &str)>) -> Checked {
    let index = match Index::build(yaml) {
        Ok(index) => index,
        Err(problem) => return Checked::unchecked(vec![problem], Unchecked::Unparsed),
    };
    // The text parses. What the deserializer still refuses (a duplicate key, a number as a
    // key, more than one document, an alias expanding past its budget) the server may take,
    // so it is a warning, and the schema is not checked.
    let object = match serde_saphyr::from_str_with_options::<Value>(yaml, deserializer_options()) {
        Ok(object) => object,
        Err(error) => {
            let problem = parse_problem(yaml, &error);
            return Checked::unchecked(vec![problem], Unchecked::Refused);
        }
    };
    let Some(schemas) = schemas else {
        return Checked::unchecked(Vec::new(), Unchecked::NoSchema);
    };
    let mut unchecked = None;
    if let Some((api_version, kind)) = of {
        let field = |name| object.get(name).and_then(Value::as_str);
        if field("apiVersion") != Some(api_version) || field("kind") != Some(kind) {
            return Checked::unchecked(Vec::new(), Unchecked::OtherKind);
        }
        if !schemas.covers(api_version, kind) {
            return Checked::unchecked(Vec::new(), Unchecked::UnknownKind);
        }
        unchecked = (!schemas.types_fields(api_version, kind)).then_some(Unchecked::Untyped);
    }
    let (issues, skipped) = schemas.check_fields(&object);
    let unchecked = unchecked.or(skipped.then_some(Unchecked::SomeFields));
    let mut problems: Vec<Problem> = issues
        .into_iter()
        .map(|issue| {
            let spot = index.spot(&issue.path, issue.anchor, yaml);
            Problem {
                line: spot.line,
                start: spot.start,
                end: spot.end,
                severity: Severity::Warning,
                message: issue.message,
            }
        })
        .collect();
    problems.sort_by_key(|p| (p.line, p.start));
    Checked {
        problems,
        unchecked,
    }
}

/// A problem from the deserializer, in text that parses: a warning.
fn parse_problem(yaml: &str, error: &serde_saphyr::Error) -> Problem {
    let (line, column) = error.location().map_or((0, 0), |at| {
        (
            u32::try_from(at.line().saturating_sub(1)).unwrap_or(u32::MAX),
            u32::try_from(at.column().saturating_sub(1)).unwrap_or(u32::MAX),
        )
    });
    let spot = Spot::at(yaml, line, column);
    Problem {
        line: spot.line,
        start: spot.start,
        end: spot.end,
        severity: Severity::Warning,
        message: deserializer_message(error),
    }
}

/// What the deserializer refused, in the editor's words for the common cases, else its own
/// first line without the location the line and column already give.
fn deserializer_message(error: &serde_saphyr::Error) -> String {
    use serde_saphyr::Error;
    match error {
        Error::DuplicateMappingKey { .. } => {
            "this key is already in the mapping; the server may keep only one of them".to_owned()
        }
        Error::MultipleDocuments { .. } => "a second document: the edit is one object".to_owned(),
        Error::Budget { .. } => "too large to check here (aliases expand too far)".to_owned(),
        other => {
            let message = other.to_string();
            let line = message.lines().next().unwrap_or(&message).trim();
            let line = line.split(" at line ").next().unwrap_or(line);
            let line = line.strip_prefix("error: ").unwrap_or(line);
            // "line 2 column 1: ..."
            let line = match line.split_once(": ") {
                Some((at, rest)) if at.starts_with("line ") && at.contains(" column ") => rest,
                _ => line,
            };
            line.trim_end_matches(':').trim().to_owned()
        }
    }
}

/// How far the deserializer goes: an alias bomb or a huge object stops at these, and is a
/// warning rather than a long check.
fn deserializer_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        with_snippet: false,
        budget: serde_saphyr::budget! {
            max_depth: 64,
            max_nodes: 100_000,
            max_aliases: 1_000,
        },
    }
}

/// A range on one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spot {
    line: u32,
    start: u32,
    end: u32,
}

impl Spot {
    fn of(span: &Span, yaml: &str) -> Spot {
        let line = to_u32(span.start.line().saturating_sub(1));
        let start = to_u32(span.start.col());
        let end = if span.end.line() == span.start.line() && span.end.col() > span.start.col() {
            to_u32(span.end.col())
        } else {
            line_end(yaml, line).max(start + 1)
        };
        Spot { line, start, end }
    }

    /// From `column` to the end of `line`, or one character where the line has none left.
    fn at(yaml: &str, line: u32, column: u32) -> Spot {
        let end = line_end(yaml, line);
        Spot {
            line,
            start: column,
            end: end.max(column + 1),
        }
    }
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The length of `line` in characters, trailing spaces left out.
fn line_end(yaml: &str, line: u32) -> u32 {
    yaml.lines()
        .nth(line as usize)
        .map_or(0, |text| to_u32(text.trim_end().chars().count()))
}

/// Where each node of the first document is: its key (or, for a list item, where it starts)
/// and, for a scalar, its value.
#[derive(Default)]
struct Index {
    keys: HashMap<Vec<Seg>, Spot>,
    scalars: HashMap<Vec<Seg>, Spot>,
}

impl Index {
    /// Reads `yaml`'s events; the first syntax error is the problem.
    fn build(yaml: &str) -> Result<Index, Problem> {
        let mut parser = Parser::new_from_str(yaml);
        let mut index = Index::default();
        let mut walker = Walker {
            yaml,
            parser: &mut parser,
            index: &mut index,
            documents: 0,
        };
        walker.stream().map_err(|(marker, message)| {
            let spot = Spot::at(
                yaml,
                to_u32(marker.line().saturating_sub(1)),
                to_u32(marker.col()),
            );
            Problem {
                line: spot.line,
                start: spot.start,
                end: spot.end,
                severity: Severity::Error,
                message,
            }
        })?;
        Ok(index)
    }

    /// Where a problem at `path` is underlined: its value if it is a scalar and the problem is
    /// about the value, else its key, else the nearest enclosing key, else the first line.
    fn spot(&self, path: &[Seg], anchor: Anchor, yaml: &str) -> Spot {
        if anchor == Anchor::Value
            && let Some(spot) = self.scalars.get(path)
        {
            return *spot;
        }
        (0..=path.len())
            .rev()
            .find_map(|len| self.keys.get(&path[..len]).copied())
            .unwrap_or_else(|| Spot::at(yaml, first_content_line(yaml), 0))
    }
}

fn first_content_line(yaml: &str) -> u32 {
    yaml.lines()
        .position(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#') && line != "---"
        })
        .map_or(0, to_u32)
}

type Failure = (Marker, String);

struct Walker<'a, 'p> {
    yaml: &'a str,
    parser: &'p mut Parser<'a, StrInput<'a>>,
    index: &'a mut Index,
    documents: usize,
}

impl Walker<'_, '_> {
    fn next(&mut self) -> Result<Option<(Event<'static>, Span)>, Failure> {
        match self.parser.next() {
            None => Ok(None),
            Some(Ok((event, span))) => Ok(Some((owned(event), span))),
            Some(Err(error)) => Err((*error.marker(), error.info())),
        }
    }

    /// Every event of the stream, so a syntax error in a later document is found too. Only
    /// the first document is indexed.
    fn stream(&mut self) -> Result<(), Failure> {
        let path = Vec::new();
        while let Some((event, span)) = self.next()? {
            match event {
                Event::DocumentStart(..) => self.documents += 1,
                Event::Scalar(..)
                | Event::MappingStart(..)
                | Event::SequenceStart(..)
                | Event::Alias(_) => {
                    let record = self.documents <= 1;
                    self.node(event, span, &path, record, 0)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn node(
        &mut self,
        event: Event<'static>,
        span: Span,
        path: &[Seg],
        record: bool,
        depth: usize,
    ) -> Result<(), Failure> {
        let opens = matches!(event, Event::MappingStart(..) | Event::SequenceStart(..));
        if opens && depth >= MAX_NESTING {
            return self.skip();
        }
        match event {
            Event::Scalar(..) | Event::Alias(_) => {
                if record {
                    self.index
                        .scalars
                        .insert(path.to_vec(), Spot::of(&span, self.yaml));
                }
                Ok(())
            }
            Event::MappingStart(..) => self.mapping(path, record, depth + 1),
            Event::SequenceStart(..) => self.sequence(path, record, depth + 1),
            _ => Ok(()),
        }
    }

    /// The rest of a mapping or list just opened, read in a loop and not indexed.
    fn skip(&mut self) -> Result<(), Failure> {
        let mut open = 1usize;
        while open > 0 {
            let Some((event, _)) = self.next()? else {
                return Ok(());
            };
            match event {
                Event::MappingStart(..) | Event::SequenceStart(..) => open += 1,
                Event::MappingEnd | Event::SequenceEnd => open -= 1,
                _ => {}
            }
        }
        Ok(())
    }

    fn mapping(&mut self, path: &[Seg], record: bool, depth: usize) -> Result<(), Failure> {
        loop {
            let Some((key, key_span)) = self.next()? else {
                return Ok(());
            };
            let child = match &key {
                Event::MappingEnd => return Ok(()),
                Event::Scalar(text, ..) => {
                    let mut child = path.to_vec();
                    child.push(Seg::Key(text.to_string()));
                    Some(child)
                }
                _ => None,
            };
            match child {
                Some(child) => {
                    if record {
                        self.index
                            .keys
                            .entry(child.clone())
                            .or_insert_with(|| Spot::of(&key_span, self.yaml));
                    }
                    let Some((value, span)) = self.next()? else {
                        return Ok(());
                    };
                    self.node(value, span, &child, record, depth)?;
                }
                // A complex key: walked over, and neither it nor its value is indexed.
                None => {
                    self.node(key, key_span, path, false, depth)?;
                    let Some((value, span)) = self.next()? else {
                        return Ok(());
                    };
                    self.node(value, span, path, false, depth)?;
                }
            }
        }
    }

    fn sequence(&mut self, path: &[Seg], record: bool, depth: usize) -> Result<(), Failure> {
        let mut at = 0;
        loop {
            let Some((event, span)) = self.next()? else {
                return Ok(());
            };
            if matches!(event, Event::SequenceEnd) {
                return Ok(());
            }
            let mut child = path.to_vec();
            child.push(Seg::Index(at));
            if record {
                let start = Spot::of(&span, self.yaml);
                self.index.keys.insert(
                    child.clone(),
                    Spot {
                        end: line_end(self.yaml, start.line).max(start.start + 1),
                        ..start
                    },
                );
            }
            self.node(event, span, &child, record, depth)?;
            at += 1;
        }
    }
}

/// An event that borrows nothing, for the kinds the walker reads.
fn owned(event: Event<'_>) -> Event<'static> {
    match event {
        Event::Scalar(text, style, anchor, _) => {
            Event::Scalar(text.into_owned().into(), style, anchor, None)
        }
        Event::MappingStart(style, anchor, _) => Event::MappingStart(style, anchor, None),
        Event::SequenceStart(style, anchor, _) => Event::SequenceStart(style, anchor, None),
        Event::MappingEnd => Event::MappingEnd,
        Event::SequenceEnd => Event::SequenceEnd,
        Event::Alias(id) => Event::Alias(id),
        Event::DocumentStart(explicit, version) => Event::DocumentStart(explicit, version),
        _ => Event::StreamEnd,
    }
}

#[cfg(test)]
#[path = "yaml_check_tests.rs"]
mod tests;
