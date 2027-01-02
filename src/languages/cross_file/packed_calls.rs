//! The calls of one file in little memory.
//!
//! An extractor keeps the facts of every file of a repository, because a
//! change in one file can give a call in another one a new meaning. Calls are
//! most of those facts: a repository of 3,200 files has close to a million. As
//! [`CallSiteFact`]s they hold many small texts, and most of those are there
//! many times. Here each text is there once for each file, and a call is a row
//! of numbers.

use std::collections::HashMap;
use std::num::{NonZeroU32, TryFromIntError};

use super::{CallKind, CallPathRoot, CallSiteFact, PathBinding, SelfForm};
use crate::ir::SourceSpan;

/// The place of a text in [`PackedCalls::ends`], from one. An `Option` of it
/// takes no more room.
type TextId = NonZeroU32;

/// The calls of one file. Empty until somebody packs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PackedCalls {
    /// Each text once, one after the other.
    texts: Box<str>,
    /// Where each text ends.
    ends: Box<[u32]>,
    /// The path segments and the own functions of all calls.
    lists: Box<[TextId]>,
    calls: Box<[PackedCall]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackedCall {
    caller_id: TextId,
    caller_name: TextId,
    callee_display: TextId,
    receiver_owner: Option<TextId>,
    receiver_type: Option<TextId>,
    dispatch_trait: Option<TextId>,
    /// Where its segments start in the lists. Its own functions come next.
    segments: u32,
    own_functions: u32,
    end: u32,
    path_root: PackedRoot,
    callee_path: Option<PackedBinding>,
    call_kind: CallKind,
    self_form: Option<SelfForm>,
    calls_local_binding: bool,
    bytes: [u32; 2],
    lines: [u32; 2],
    start_column: Option<u32>,
    end_column: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackedRoot {
    Unqualified,
    CurrentCrate,
    Leading(TextId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackedBinding {
    InCrate(TextId),
    Named(TextId),
    External,
}

/// A number that does not fit is a [`TryFromIntError`].
fn narrow(number: usize) -> Result<u32, TryFromIntError> {
    u32::try_from(number)
}

/// The texts of a file while it is packed.
#[derive(Default)]
struct Texts<'a> {
    ids: HashMap<&'a str, TextId>,
    all: String,
    ends: Vec<u32>,
}

impl<'a> Texts<'a> {
    fn id(&mut self, text: &'a str) -> Result<TextId, TryFromIntError> {
        if let Some(id) = self.ids.get(text) {
            return Ok(*id);
        }
        self.all.push_str(text);
        self.ends.push(narrow(self.all.len())?);
        let id = TextId::try_from(narrow(self.ends.len())?)?;
        self.ids.insert(text, id);
        Ok(id)
    }

    fn maybe(&mut self, text: Option<&'a String>) -> Result<Option<TextId>, TryFromIntError> {
        text.map(|text| self.id(text)).transpose()
    }

    fn call(
        &mut self,
        lists: &mut Vec<TextId>,
        call: &'a CallSiteFact,
    ) -> Result<PackedCall, TryFromIntError> {
        let segments = narrow(lists.len())?;
        for segment in &call.callee_segments {
            lists.push(self.id(segment)?);
        }
        let own_functions = narrow(lists.len())?;
        for function in &call.own_functions {
            lists.push(self.id(function)?);
        }
        Ok(PackedCall {
            caller_id: self.id(&call.caller_id)?,
            caller_name: self.id(&call.caller_name)?,
            callee_display: self.id(&call.callee_display)?,
            receiver_owner: self.maybe(call.receiver_owner.as_ref())?,
            receiver_type: self.maybe(call.receiver_type.as_ref())?,
            dispatch_trait: self.maybe(call.dispatch_trait.as_ref())?,
            segments,
            own_functions,
            end: narrow(lists.len())?,
            path_root: match &call.path_root {
                CallPathRoot::Unqualified => PackedRoot::Unqualified,
                CallPathRoot::CurrentCrate => PackedRoot::CurrentCrate,
                CallPathRoot::Leading(name) => PackedRoot::Leading(self.id(name)?),
            },
            callee_path: match &call.callee_path {
                None => None,
                Some(PathBinding::InCrate(path)) => Some(PackedBinding::InCrate(self.id(path)?)),
                Some(PathBinding::Named(path)) => Some(PackedBinding::Named(self.id(path)?)),
                Some(PathBinding::External) => Some(PackedBinding::External),
            },
            call_kind: call.call_kind,
            self_form: call.self_form,
            calls_local_binding: call.calls_local_binding,
            bytes: [narrow(call.span.start_byte)?, narrow(call.span.end_byte)?],
            lines: [narrow(call.span.start_line)?, narrow(call.span.end_line)?],
            start_column: call.span.start_column.map(narrow).transpose()?,
            end_column: call.span.end_column.map(narrow).transpose()?,
        })
    }
}

impl PackedCalls {
    /// Fails when a number does not fit, which takes a file of 4 GB.
    pub(super) fn new(calls: &[CallSiteFact]) -> Result<Self, TryFromIntError> {
        let mut texts = Texts::default();
        let mut lists = Vec::new();
        let calls: Result<Box<[PackedCall]>, TryFromIntError> = calls
            .iter()
            .map(|call| texts.call(&mut lists, call))
            .collect();
        Ok(Self {
            calls: calls?,
            texts: texts.all.into_boxed_str(),
            ends: texts.ends.into_boxed_slice(),
            lists: lists.into_boxed_slice(),
        })
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// The calls as they were, in their order, one at a time.
    pub(super) fn iter(&self) -> impl Iterator<Item = CallSiteFact> + '_ {
        self.calls.iter().map(|call| self.unpack(call))
    }

    fn text(&self, id: TextId) -> String {
        let place = id.get() as usize - 1;
        let start = match place {
            0 => 0,
            _ => self.ends[place - 1] as usize,
        };
        self.texts[start..self.ends[place] as usize].to_owned()
    }

    fn list(&self, start: u32, end: u32) -> Vec<String> {
        let ids = &self.lists[start as usize..end as usize];
        ids.iter().map(|id| self.text(*id)).collect()
    }

    fn unpack(&self, call: &PackedCall) -> CallSiteFact {
        let maybe = |id: Option<TextId>| id.map(|id| self.text(id));
        CallSiteFact {
            caller_id: self.text(call.caller_id),
            caller_name: self.text(call.caller_name),
            callee_display: self.text(call.callee_display),
            callee_segments: self.list(call.segments, call.own_functions),
            call_kind: call.call_kind,
            path_root: match call.path_root {
                PackedRoot::Unqualified => CallPathRoot::Unqualified,
                PackedRoot::CurrentCrate => CallPathRoot::CurrentCrate,
                PackedRoot::Leading(name) => CallPathRoot::Leading(self.text(name)),
            },
            receiver_owner: maybe(call.receiver_owner),
            receiver_type: maybe(call.receiver_type),
            dispatch_trait: maybe(call.dispatch_trait),
            callee_path: call.callee_path.map(|path| match path {
                PackedBinding::InCrate(path) => PathBinding::InCrate(self.text(path)),
                PackedBinding::Named(path) => PathBinding::Named(self.text(path)),
                PackedBinding::External => PathBinding::External,
            }),
            self_form: call.self_form,
            calls_local_binding: call.calls_local_binding,
            own_functions: self.list(call.own_functions, call.end),
            span: SourceSpan {
                start_byte: call.bytes[0] as usize,
                end_byte: call.bytes[1] as usize,
                start_line: call.lines[0] as usize,
                end_line: call.lines[1] as usize,
                start_column: call.start_column.map(|column| column as usize),
                end_column: call.end_column.map(|column| column as usize),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::BTreeMap;

    use super::super::FileFacts;
    use super::super::incremental::tests::{Rng, random_tree};
    use super::*;

    #[test]
    fn packed_calls_come_back_as_they_were() {
        let (mut seen, mut without_column, mut empty_text) = (0, 0, 0);
        for seed in 0..200 {
            for (_, mut facts) in random_tree(&mut Rng(seed)) {
                for (place, call) in facts.call_sites.iter_mut().enumerate() {
                    if place % 2 == 0 {
                        call.span.start_column = None;
                        without_column += 1;
                    } else {
                        call.span.start_column = Some(place);
                        call.callee_display.clear();
                        call.callee_segments.push("größe".to_owned());
                        empty_text += 1;
                    }
                }
                let before = facts.call_sites.clone();
                seen += before.len();
                facts.pack();
                assert!(facts.call_sites.is_empty());
                let after: Vec<_> = facts.calls().map(Cow::into_owned).collect();
                assert_eq!(after, before, "seed {seed}");
                // A second time loses nothing.
                facts.pack();
                assert_eq!(facts.calls().count(), before.len());
            }
        }
        assert!(seen > 0 && without_column > 0 && empty_text > 0);
    }

    #[test]
    fn a_file_with_only_calls_is_not_empty_when_packed() {
        let trees = (0..50).map(|seed| random_tree(&mut Rng(seed)));
        let call = trees
            .flat_map(BTreeMap::into_values)
            .find_map(|facts| facts.call_sites.first().cloned())
            .unwrap();
        let mut facts = FileFacts {
            call_sites: vec![call],
            ..FileFacts::default()
        };
        facts.pack();
        assert!(!facts.is_empty());
    }

    #[test]
    fn a_number_that_does_not_fit_leaves_the_calls_as_they_are() {
        let tree = random_tree(&mut Rng(3));
        let mut calls: Vec<_> = tree.into_values().flat_map(|f| f.call_sites).collect();
        assert!(PackedCalls::new(&calls).is_ok());
        calls[0].span.end_byte = usize::MAX;
        assert!(PackedCalls::new(&calls).is_err());
        let mut facts = FileFacts {
            call_sites: calls.clone(),
            ..FileFacts::default()
        };
        facts.pack();
        assert_eq!(facts.call_sites, calls);
    }
}
