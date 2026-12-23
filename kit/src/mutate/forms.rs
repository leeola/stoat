//! What tells the form of a record, a list, and a string that go into a RON file.
//!
//! RON writes a record as a map or as the fields of a struct, and a list as `[1, 2]`
//! or as the tuple `(1, 2)`. It writes a string as `"a"`, the char `'a'`, the bytes
//! `b"a"`, or the range `0..5`. A loader takes only the one that its type asks for, and
//! no Kit value holds which.
//!
//! The file is one value of a Rust type, so a value's place in it tells the type. The
//! elements of a list have one type, and so do the values of a map. The fields of a
//! struct and the parts of a tuple have a type each, which is the same in every
//! element of a list of them. A value that is `None` at one place, or is not there at
//! all, can so go by another that stands at the same place of the types.

use crate::{
    doc::{Form, NodeRef},
    mutate,
    value::Kind,
};
use std::{collections::BTreeMap, iter};

/// The forms of the values at one place of a RON file's types, and those of the
/// values they hold.
#[derive(Default)]
pub(super) struct Forms {
    /// The form of the last list there.
    list: Option<Form>,
    /// The form of the last record there.
    record: Option<Form>,
    /// The form of the last string there.
    string: Option<Form>,
    /// The last entry of the last map there, whose key is of the type that all keys of
    /// the map have.
    last: Option<NodeRef>,
    /// The forms of the elements of a list and of the values of a map.
    any: Option<Box<Forms>>,
    /// The forms of each part of a tuple.
    parts: Vec<Forms>,
    /// The forms of each field of a struct.
    fields: BTreeMap<Box<str>, Forms>,
    /// The forms of what each struct or variant with a name holds, by the name.
    payloads: BTreeMap<Box<str>, Forms>,
}

impl Forms {
    /// The forms of `root` and of all it holds, which the walk reads once.
    pub(super) fn of(root: &NodeRef) -> Self {
        let mut forms = Self::default();
        forms.take(root);
        forms
    }

    /// The forms at the place that `node`, a value of the file, has in its types.
    pub(super) fn at(&self, node: &NodeRef) -> Option<&Self> {
        let Some(parent) = node.parent() else {
            return Some(self);
        };
        let there = self.at(&parent)?;
        match parent.kind() {
            Kind::List => there.element(parent.form(), node.position() as usize),
            Kind::Record => there.entry(parent.form(), node.key().unwrap_or_default()),
            _ => there.payloads.get(parent.tag()?),
        }
    }

    /// The forms of the entry `key` of a record in `form`.
    pub(super) fn entry(&self, form: Form, key: &str) -> Option<&Self> {
        match form {
            Form::Fields => self.fields.get(key),
            _ => self.any.as_deref(),
        }
    }

    /// The forms of the element at `at` of a list in `form`.
    fn element(&self, form: Form, at: usize) -> Option<&Self> {
        match form {
            Form::Tuple => self.parts.get(at),
            _ => self.any.as_deref(),
        }
    }

    /// These forms, or else those of a payload in them, where they have a value of
    /// `kind`.
    fn held(&self, kind: Kind) -> Option<(&Self, Form)> {
        let form = match kind {
            Kind::List => self.list,
            Kind::Record => self.record,
            _ => self.string,
        };
        let own = form.map(|form| (self, form));
        own.or_else(|| {
            self.payloads
                .values()
                .find_map(|payload| payload.held(kind))
        })
    }

    /// The last entry of the last map here, whose key tells how another map of the type
    /// spells its keys.
    pub(super) fn last_entry(&self) -> Option<&NodeRef> {
        self.held(Kind::Record)?.0.last.as_ref()
    }

    /// Adds the forms of `node` and of all it holds.
    fn take(&mut self, node: &NodeRef) {
        let form = node.form();
        let children = iter::successors(node.first_child(), NodeRef::next_sibling);
        match node.kind() {
            Kind::List => {
                self.list = Some(form);
                for (at, child) in children.enumerate() {
                    if form != Form::Tuple {
                        self.any.get_or_insert_default().take(&child);
                        continue;
                    }
                    if at == self.parts.len() {
                        self.parts.push(Self::default());
                    }
                    self.parts[at].take(&child);
                }
            },
            Kind::Record => {
                self.record = Some(form);
                for child in children {
                    if form == Form::Fields {
                        let key = child.key().unwrap_or_default();
                        named(&mut self.fields, key).take(&child);
                        continue;
                    }
                    self.any.get_or_insert_default().take(&child);
                    self.last = Some(child);
                }
            },
            Kind::Tagged => {
                let payload = children.last();
                let Some((tag, payload)) = node.tag().zip(payload) else {
                    return;
                };
                named(&mut self.payloads, tag).take(&payload);
            },
            Kind::String => self.string = Some(form),
            _ => {},
        }
    }
}

/// The forms of `name` in `places`, which gain the name where they lack it.
fn named<'a>(places: &'a mut BTreeMap<Box<str>, Forms>, name: &str) -> &'a mut Forms {
    if !places.contains_key(name) {
        places.insert(Box::from(name), Forms::default());
    }
    places.get_mut(name).expect("the name is there")
}

/// What tells the form of one value that goes into a RON file.
#[derive(Clone, Default)]
pub(super) struct Like<'a> {
    /// The value whose place it takes, or for one more the last of its list or its map.
    ///
    /// It tells before the forms do, since a loader can take several forms at one place.
    pub(super) there: Option<NodeRef>,
    /// The forms at its place of the file's types.
    pub(super) forms: Option<&'a Forms>,
}

impl<'a> Like<'a> {
    /// The form that a value of `kind` has here, or `None` where the file does not
    /// tell.
    pub(super) fn form(&self, kind: Kind) -> Option<Form> {
        let own = self.held(kind).map(|there| there.form());
        own.or_else(|| Some(self.forms?.held(kind)?.1))
    }

    /// What tells the forms of the elements of a list in `form`, each by its place.
    ///
    /// The elements of a list have one type, so the last one there tells for one past
    /// the end. The parts of a tuple have a type each.
    pub(super) fn elements(&self, form: Form) -> impl Fn(usize) -> Self {
        let there = self.held(Kind::List);
        let there = there.map_or_else(Vec::new, |list| list.children());
        let last = there.last().filter(|_| form != Form::Tuple).cloned();
        let forms = self.forms.and_then(|forms| forms.held(Kind::List));
        move |at| Self {
            there: there.get(at).cloned().or_else(|| last.clone()),
            forms: forms.and_then(|(forms, _)| forms.element(form, at)),
        }
    }

    /// What tells the forms of the entries of a record in `form`, each by its key.
    pub(super) fn entries(&self, form: Form) -> impl Fn(&str) -> Self {
        let there = self.held(Kind::Record);
        let last = there.as_ref().and_then(mutate::last_in_map);
        let forms = self.forms.and_then(|forms| forms.held(Kind::Record));
        move |key| {
            let own = there.as_ref().and_then(|record| record.child(key));
            Self {
                there: own.or_else(|| last.clone()),
                forms: forms.and_then(|(forms, _)| forms.entry(form, key)),
            }
        }
    }

    /// The entry whose key tells how a map here spells a key, by that key, or `None`
    /// where the file has no such map.
    ///
    /// The name of a struct's field tells nothing of the keys of a map.
    pub(super) fn keys(&self) -> impl Fn(&str) -> Option<NodeRef> {
        let map = self
            .held(Kind::Record)
            .filter(|record| record.form() == Form::Map);
        let last = map.as_ref().and_then(mutate::last_in_map);
        let last = last.or_else(|| self.forms?.last_entry().cloned());
        move |key| {
            let own = map.as_ref().and_then(|map| map.child(key));
            own.or_else(|| last.clone())
        }
    }

    /// What tells the form of the payload under `tag`.
    pub(super) fn payload(&self, tag: &str) -> Self {
        let alike = self.there.as_ref().filter(|node| node.tag() == Some(tag));
        Self {
            there: alike.and_then(NodeRef::payload),
            forms: self.forms.and_then(|forms| forms.payloads.get(tag)),
        }
    }

    /// The value of `kind` there, which stands inside every tag.
    fn held(&self, kind: Kind) -> Option<NodeRef> {
        mutate::held(self.there.as_ref()?, kind)
    }
}
