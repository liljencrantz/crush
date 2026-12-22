use crate::lang::any_str::AnyStr;
use crate::lang::ast::location::Location;
use crate::lang::ast::tracked_string::TrackedString;
use crate::lang::errors::{CrushResult, data_error, error};
use crate::lang::serialization::model::source::Replacement;
use crate::lang::serialization::model::{Element, element, source};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at, model};
use arcstr::ArcStr;
use std::fmt::{Debug, Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum SourceType {
    Input,
    // Arc<Path>, not PathBuf -- Source (and everything that embeds one: Job,
    // CommandInvocation, ValueDefinition's Source-carrying variants, ...) derives
    // Clone, and a plain PathBuf clone allocates a fresh heap copy of the path every
    // time, on every one of those -- which is on the hot path of literally every job
    // and command evaluation for any script run from a file (SourceType::Input only
    // covers interactive one-liners). An Arc<Path> clone is just a refcount bump.
    File(Arc<Path>),
}

/// A Source tracks the start and end of the definition of something in source code. It is used
/// by jobs, closures, commands, etc in order to be able to give good error reporting.
#[derive(Clone, Debug)]
pub struct Source {
    source_type: SourceType,
    string: ArcStr,
    location: Location,
    replacement: Option<ArcStr>,
}

impl Display for Source {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.text(), f)
    }
}

impl Display for SourceType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceType::Input => Ok(()),
            SourceType::File(path) => {
                path.fmt(f)?;
                f.write_str(":\n")
            }
        }
    }
}

impl Source {
    pub fn new(source_type: SourceType, string: impl Into<ArcStr>) -> Source {
        let string = string.into();
        Source {
            source_type,
            location: Location::new(0, string.len()),
            string,
            replacement: None,
        }
    }

    pub fn start_line(&self) -> usize {
        self.string[0..self.location.start].lines().count()
    }

    /// The 1-based line number this source's span starts on, counted in its whole
    /// original text.
    pub fn line_number(&self) -> usize {
        self.string[0..self.location.start].matches('\n').count() + 1
    }

    pub fn substring(&self, location: Location) -> Source {
        Source {
            source_type: self.source_type.clone(),
            string: self.string.clone(),
            location,
            replacement: None,
        }
    }

    pub fn subtrackedstring(&self, ts: &TrackedString) -> Source {
        if ts.string != self.string[ts.location.start..ts.location.end] {
            Source {
                source_type: self.source_type.clone(),
                string: self.string.clone(),
                location: ts.location,
                replacement: Some(ArcStr::from(ts.string.as_str())),
            }
        } else {
            Source {
                source_type: self.source_type.clone(),
                string: self.string.clone(),
                location: ts.location,
                replacement: None,
            }
        }
    }

    pub fn location(&self) -> Location {
        self.location
    }

    /// This source, extended to the end of `other` when `other` is later text of the
    /// same source string (a command's name extended to its last argument, giving the
    /// whole invocation); otherwise this source unchanged.
    pub fn extended_to(&self, other: &Source) -> Source {
        if self.string == other.string
            && self.replacement.is_none()
            && other.location.end > self.location.end
            && other.location.end <= self.string.len()
        {
            self.substring(Location::new(self.location.start, other.location.end))
        } else {
            self.clone()
        }
    }

    /// The file this source came from, if any -- None for input typed directly at an
    /// interactive prompt rather than read from a file.
    pub fn file(&self) -> Option<&Path> {
        match &self.source_type {
            SourceType::Input => None,
            SourceType::File(file) => Some(file),
        }
    }

    /// The literal text this `Source` refers to, as an `AnyStr` -- zero-copy (just an
    /// `ArcStr` clone and a `Location`) in the common case where this source's span is
    /// exactly what's at that location in the original text; a cheap `ArcStr` clone
    /// (not a fresh allocation) in the rarer case where `replacement` is set, i.e. the
    /// tracked string it came from (see `subtrackedstring`) had already diverged from
    /// the literal source text (e.g. after escape-sequence processing). Replaces the
    /// former separate `string()`/`str()` methods -- callers that need an owned
    /// `String` can still get one via `.to_string()`; most can just use the `AnyStr`
    /// directly via `Deref<Target = str>`/`Display`.
    pub fn text(&self) -> AnyStr {
        match &self.replacement {
            Some(s) => AnyStr::Owned(s.clone()),
            None => AnyStr::slice_of(self.string.clone(), self.location),
        }
    }

    pub fn trace(&self, name: &Option<AnyStr>) -> String {
        if let Ok((line_number, _previous_line, current_line)) = self.show_internal() {
            let name = name.as_ref().map(|s| s.as_str()).unwrap_or("<anonymous>");
            let mut res = match &self.source_type {
                SourceType::Input => format!("<input> ({}):", name),
                SourceType::File(file) => {
                    format!("File {}, line {} ({}):", file.display(), line_number, name)
                }
            };

            res.push('\n');
            res.push_str(current_line.as_str());
            res
        } else {
            "<error>".to_string()
        }
    }

    pub fn show(&self) -> CrushResult<String> {
        let (line_number, previous_line, current_line) = self.show_internal()?;

        match &self.source_type {
            SourceType::Input => Ok(current_line),
            SourceType::File(file) => match previous_line {
                None => Ok(format!(
                    "{}:\n{} {}",
                    file.display(),
                    line_number,
                    current_line
                )),
                Some(previous) => Ok(format!(
                    "{}:\n{:<3} {}\n{:<3} {}",
                    file.display(),
                    line_number - 1,
                    previous,
                    line_number,
                    current_line
                )),
            },
        }
    }

    pub fn show_internal(&self) -> CrushResult<(usize, Option<String>, String)> {
        let mut previous_line = None;
        let mut current_line = Vec::new();
        let mut is_highlight = false;
        let mut line = 1;

        for (idx, chr) in self.string.bytes().enumerate() {
            match (
                idx >= self.location.start,
                idx >= self.location.end,
                chr as char,
            ) {
                (_, true, '\n') => break,
                (false, _, '\n') => {
                    line += 1;
                    previous_line = Some(current_line.clone());
                    current_line.clear()
                }
                (_, _, _) => {
                    if idx == self.location.start {
                        current_line.append(&mut "\x1b[31m".as_bytes().to_vec());
                        is_highlight = true;
                    }
                    current_line.push(chr);
                    if idx == self.location.end {
                        current_line.append(&mut "\x1b[0m".as_bytes().to_vec());
                        is_highlight = false;
                    }
                }
            }
        }
        if is_highlight {
            current_line.append(&mut "\x1b[0m".as_bytes().to_vec());
        }
        match previous_line {
            None => Ok((line, None, String::try_from(current_line)?)),
            Some(p) => Ok((
                line,
                Some(String::try_from(p)?),
                String::try_from(current_line)?,
            )),
        }
    }
}

impl Serializable<Source> for Source {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Source> {
        match element_at(id, elements)? {
            element::Element::Source(s) => {
                let replacement = match s.replacement.as_ref() {
                    None => None,
                    Some(Replacement::HasReplacement(_)) => None,
                    Some(Replacement::ReplacementValue(idx)) => Some(ArcStr::deserialize(
                        *idx as usize,
                        elements,
                        state,
                    )?),
                };
                let source_type = match s.source_type.as_ref() {
                    None => SourceType::Input,
                    Some(source::SourceType::Input(_)) => SourceType::Input,
                    Some(source::SourceType::File(idx)) => SourceType::File(Arc::from(
                        PathBuf::deserialize(*idx as usize, elements, state)?,
                    )),
                };
                let string = ArcStr::deserialize(s.string as usize, elements, state)?;
                let location = Location::deserialize(s.location as usize, elements, state)?;
                // `Source` slices `string` by `location` (`line_number`, `text`,
                // error traces), so a location off the wire that falls outside it, or
                // splits a UTF-8 character, must be rejected here rather than panic
                // whenever this source is first shown.
                if location.start > location.end
                    || string.get(location.start..location.end).is_none()
                {
                    return data_error(format!(
                        "Corrupt pup value: source location {}..{} is not within its {}-byte string",
                        location.start,
                        location.end,
                        string.len()
                    ));
                }
                Ok(Source {
                    string,
                    location,
                    replacement,
                    source_type,
                })
            }
            _ => error(format!(
                "Expected a source, got something else on index {}",
                id
            )),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let string = self.string.serialize(elements, state)? as u64;
        let location = self.location.serialize(elements, state)? as u64;
        let replacement = Some(match self.replacement.as_ref() {
            None => Replacement::HasReplacement(false),
            Some(replacement) => {
                Replacement::ReplacementValue(replacement.serialize(elements, state)? as u64)
            }
        });

        let source_type = Some(match &self.source_type {
            SourceType::Input => source::SourceType::Input(true),
            SourceType::File(f) => {
                source::SourceType::File(f.to_path_buf().serialize(elements, state)? as u64)
            }
        });

        let idx = elements.len();
        elements.push(Element {
            element: Some(element::Element::Source(model::Source {
                string,
                location,
                replacement,
                source_type,
            })),
        });
        Ok(idx)
    }
}
