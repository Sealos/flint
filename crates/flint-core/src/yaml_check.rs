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
    /// The schema disagrees. The server decides, so a review still runs.
    Warning,
}

/// One problem, at a place in the text. Lines and columns count from 0, in characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub line: u32,
    pub start: u32,
    pub end: u32,
    pub severity: Severity,
    pub message: String,
}

/// The problems in `yaml`: its first syntax error, or else what `schemas` find in the object.
/// With no schema (the cluster's could not be read, or the object's kind is not in it) only the
/// syntax is checked.
pub fn check(yaml: &str, schemas: Option<&ObjectSchemas>) -> Vec<Problem> {
    let index = match Index::build(yaml) {
        Ok(index) => index,
        Err(problem) => return vec![problem],
    };
    let object = match serde_saphyr::from_str::<Value>(yaml) {
        Ok(object) => object,
        Err(error) => return vec![parse_problem(yaml, &error)],
    };
    let Some(schemas) = schemas else {
        return Vec::new();
    };
    schemas
        .check(&object)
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
        .collect()
}

/// A problem from the deserializer: duplicate keys and the like, which parse as events.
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
        severity: Severity::Error,
        message: first_line(&error.to_string()),
    }
}

/// The first line of a message, without the location the line and column already give.
fn first_line(message: &str) -> String {
    let line = message.lines().next().unwrap_or(message).trim();
    let line = line.split(" at line ").next().unwrap_or(line);
    let line = line.strip_prefix("error: ").unwrap_or(line);
    line.trim_end_matches(':').trim().to_owned()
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
                    self.node(event, span, &path, record)?;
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
    ) -> Result<(), Failure> {
        match event {
            Event::Scalar(..) | Event::Alias(_) => {
                if record {
                    self.index
                        .scalars
                        .insert(path.to_vec(), Spot::of(&span, self.yaml));
                }
                Ok(())
            }
            Event::MappingStart(..) => self.mapping(path, record),
            Event::SequenceStart(..) => self.sequence(path, record),
            _ => Ok(()),
        }
    }

    fn mapping(&mut self, path: &[Seg], record: bool) -> Result<(), Failure> {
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
                    self.node(value, span, &child, record)?;
                }
                // A complex key: walked over, and neither it nor its value is indexed.
                None => {
                    self.node(key, key_span, path, false)?;
                    let Some((value, span)) = self.next()? else {
                        return Ok(());
                    };
                    self.node(value, span, path, false)?;
                }
            }
        }
    }

    fn sequence(&mut self, path: &[Seg], record: bool) -> Result<(), Failure> {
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
            self.node(event, span, &child, record)?;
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
