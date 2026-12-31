//! The diff of two versions of a structured file, such as JSON, RON, or YAML,
//! node by node along their paths.

use crate::{
    doc::{Doc, Form, Format, NodeId, NodeRef},
    value::Kind,
};
use std::{collections::HashSet, iter, sync::Arc};

/// How a node of one version differs from its counterpart in the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Same,
    /// Only the working copy holds the node.
    Added,
    /// Only the base holds the node.
    Removed,
    /// The two nodes spell different values, as two scalars or two nodes of
    /// different kinds can.
    Value,
    /// The two nodes hold nodes that differ.
    Inside,
}

/// One of the two versions a diff compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Base,
    Working,
}

/// A row of the side-by-side view, a node of the base, of the working copy,
/// or one of each at one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePair {
    /// The base's node, or `None` for a node the working copy adds.
    pub base: Option<NodeId>,
    /// The working copy's node, or `None` for a node the working copy
    /// removes.
    pub working: Option<NodeId>,
    pub change: Change,
    /// The count of containers around the pair, 0 for the roots.
    pub depth: u16,
    /// The side whose node a separator follows when the other's has none, as
    /// after an entry that stopped being its container's last.
    pub comma: Option<Side>,
}

/// Two versions of a structured file, the base and the working copy, as the
/// rows a side-by-side view draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeDiff {
    /// The pairs in display order, a container's pair before the pairs of
    /// the nodes it holds.
    pub pairs: Vec<NodePair>,
    /// Each key that paired the elements of an array, once, in the order of
    /// the first array it paired.
    pub array_keys: Vec<Arc<str>>,
    /// The count of [`Change::Added`] pairs.
    pub added: usize,
    /// The count of [`Change::Removed`] pairs.
    pub removed: usize,
    /// The count of [`Change::Value`] pairs.
    pub changed: usize,
}

/// The pairs a diff has pushed, and the keys its arrays paired on.
#[derive(Default)]
struct Walk {
    pairs: Vec<NodePair>,
    array_keys: Vec<Arc<str>>,
}

impl Walk {
    /// Pushes the pair of `base` and `working` at `depth`, then the pairs of
    /// the nodes they hold, and answers the pair's change.
    fn pair(&mut self, base: &NodeRef, working: &NodeRef, depth: u16) -> Change {
        let at = self.pairs.len();
        self.pairs.push(NodePair {
            base: Some(base.id()),
            working: Some(working.id()),
            change: Change::Same,
            depth,
            comma: comma(base, working),
        });

        let (held_base, held_working) = (innermost(base), innermost(working));
        let change = match (held_base.kind(), held_working.kind()) {
            _ if merges(base) && merges(working) => Change::Same,
            _ if !same_yaml_tag(base, working) => Change::Value,
            (Kind::Record, Kind::Record) if same_tags(base, working) => {
                self.records(&held_base, &held_working, depth + 1)
            },
            (Kind::List, Kind::List) if same_tags(base, working) => {
                self.lists(&held_base, &held_working, depth + 1)
            },
            _ if same_text(base, working) => Change::Same,
            _ => Change::Value,
        };
        self.pairs[at].change = change;
        change
    }

    /// Pushes the pairs of the fields of two records, which pair by key.
    fn records(&mut self, base: &NodeRef, working: &NodeRef, depth: u16) -> Change {
        let (base_keys, base): (Vec<Arc<str>>, Vec<NodeRef>) = base.entries().into_iter().unzip();
        let (working_keys, working): (Vec<Arc<str>>, Vec<NodeRef>) =
            working.entries().into_iter().unzip();
        let order = super::merge_order(&base_keys, &working_keys);
        self.members(order, &base, &working, depth)
    }

    /// Pushes the pairs of the elements of two lists, which pair by the
    /// lists' array key when they have one and else by index.
    ///
    /// The records of two YAML merge keys pair by the aliases that they come through.
    fn lists(&mut self, base: &NodeRef, working: &NodeRef, depth: u16) -> Change {
        let merge = base.form() == Form::Merge && working.form() == Form::Merge;
        let base = base.children();
        let working = working.children();

        let order = if merge {
            super::merge_order(&alias_names(&base), &alias_names(&working))
        } else if let Some(key) = array_key(&base, &working) {
            let order = super::merge_order(&key_texts(&base, &key), &key_texts(&working, &key));
            if !self.array_keys.contains(&key) {
                self.array_keys.push(key);
            }
            order
        } else {
            super::by_position(base.len(), working.len())
        };
        self.members(order, &base, &working, depth)
    }

    /// Pushes a pair for each of `order`, the indexes into `base` and
    /// `working` of the nodes two containers hold, and answers
    /// [`Change::Inside`] when a pair is not [`Change::Same`].
    fn members(
        &mut self,
        order: Vec<(Option<usize>, Option<usize>)>,
        base: &[NodeRef],
        working: &[NodeRef],
        depth: u16,
    ) -> Change {
        let mut change = Change::Same;
        for (base_at, working_at) in order {
            let base = base_at.map(|at| &base[at]);
            let working = working_at.map(|at| &working[at]);
            let mut held = [base, working].into_iter().flatten();
            if held.all(NodeRef::merged_in_place) {
                continue;
            }

            let member = match (base, working) {
                (Some(base), Some(working)) => self.pair(base, working, depth),
                _ => self.lone(base, working, depth),
            };
            if member != Change::Same {
                change = Change::Inside;
            }
        }
        change
    }

    /// Pushes the pair of a node only one version holds, which stands for
    /// the node's whole subtree, [`Change::Removed`] for a node of `base` and
    /// [`Change::Added`] for one of `working`.
    fn lone(&mut self, base: Option<&NodeRef>, working: Option<&NodeRef>, depth: u16) -> Change {
        let change = if base.is_some() {
            Change::Removed
        } else {
            Change::Added
        };
        self.pairs.push(NodePair {
            base: base.map(NodeRef::id),
            working: working.map(NodeRef::id),
            change,
            depth,
            comma: None,
        });
        change
    }
}

/// The diff of `base` and `working`, two versions of one structured file.
///
/// Two records pair their fields by key. Two lists pair their elements by
/// an array key when they share one, so an element that moved pairs with
/// itself, and else by index. A node only one version holds is one pair
/// for its whole subtree.
///
/// An array's key is the first key, in its first element's order, that
/// every element of both versions holds as a scalar whose text is unique in
/// each version. An array with an element that is no record has none. The `<<`
/// of a YAML merge key is never one, since an element that merges another record
/// is still the same element.
///
/// Two scalars compare by their text, so a value spelled another way, as
/// `1.0` and `1.00`, is a change. Two containers compare by what they hold,
/// so the space between their nodes changes nothing. A tagged value, such
/// as a RON struct, compares as the record or list it tags when both
/// versions hold it under the same tags, and else by its text. A value of a
/// YAML file whose tag changes, as `!Ref a` to `!Sub a`, is a change whatever it
/// holds.
///
/// A value that a YAML alias copies in compares by the text at its anchor, so
/// a change there counts once more at each alias. A merge key over a list
/// pairs its aliases by name, and what they bring in changes beside it. An
/// entry that comes from a record in the merge key's own text has its pair in
/// that record, and one beside the merge key only when its counterpart comes
/// from elsewhere.
pub fn diff(base: &Arc<Doc>, working: &Arc<Doc>) -> TreeDiff {
    let mut walk = Walk::default();
    walk.pair(&base.root(), &working.root(), 0);

    let count = |change| {
        walk.pairs
            .iter()
            .filter(|pair| pair.change == change)
            .count()
    };
    let (added, removed, changed) = (
        count(Change::Added),
        count(Change::Removed),
        count(Change::Value),
    );
    TreeDiff {
        pairs: walk.pairs,
        array_keys: walk.array_keys,
        added,
        removed,
        changed,
    }
}

/// The side whose node a separator follows when the other's has none.
fn comma(base: &NodeRef, working: &NodeRef) -> Option<Side> {
    match (base.separator(), working.separator()) {
        (Some(_), None) => Some(Side::Base),
        (None, Some(_)) => Some(Side::Working),
        _ => None,
    }
}

/// The node that holds `node`'s value inside every tag around it, `node`
/// itself when it has no tag.
fn innermost(node: &NodeRef) -> NodeRef {
    iter::successors(Some(node.clone()), NodeRef::payload)
        .last()
        .unwrap_or_else(|| node.clone())
}

/// Whether `base` and `working` hold their values under the same tags, the
/// outermost first.
fn same_tags(base: &NodeRef, working: &NodeRef) -> bool {
    let tags = |node: &NodeRef| {
        iter::successors(Some(node.clone()), NodeRef::payload)
            .map(|node| node.tag().map(str::to_string))
    };
    tags(base).eq(tags(working))
}

/// Whether the values of `base` and `working` have the same YAML tag in front of
/// them, such as `!Ref`, or both have none.
fn same_yaml_tag(base: &NodeRef, working: &NodeRef) -> bool {
    if base.doc().format() != Format::Yaml {
        return true;
    }
    let nodes = [spelled(base), spelled(working)];
    let [base, working] = nodes
        .each_ref()
        .map(|node| node.doc().text().get(node.tag_span()?));
    base == working
}

/// Whether `node` is an alias in the list of a YAML merge key.
///
/// The entries that it brings in stand beside the merge key, so it compares by the
/// name of its anchor, as the alias of a merge key without a list does.
fn merges(node: &NodeRef) -> bool {
    node.form() == Form::Alias && node.parent().is_some_and(|list| list.form() == Form::Merge)
}

/// The anchor that each of `records`, the elements of a merge key's list, comes
/// through, or `None` for a record of the list's own text.
fn alias_names(records: &[NodeRef]) -> Vec<Option<&str>> {
    records.iter().map(NodeRef::alias).collect()
}

/// The key two lists' elements pair by, or `None` when they have none.
///
/// The key is the first key, in the order of the first element, that every
/// element of `base` and `working` holds as a scalar whose text is unique
/// among the elements of each.
fn array_key(base: &[NodeRef], working: &[NodeRef]) -> Option<Arc<str>> {
    let first = base.first().or(working.first())?;
    first
        .entries()
        .into_iter()
        .map(|(key, _)| key)
        .find(|key| is_key(base, key) && is_key(working, key))
}

/// Whether every one of `elements` holds `key` as a scalar and no two of
/// them spell it alike.
fn is_key(elements: &[NodeRef], key: &str) -> bool {
    let mut seen = HashSet::new();
    elements
        .iter()
        .all(|element| scalar_text(element, key).is_some_and(|text| seen.insert(text)))
}

/// The text of each element's `key`, which [`array_key`] found every one of
/// `elements` to hold.
fn key_texts<'a>(elements: &'a [NodeRef], key: &str) -> Vec<&'a str> {
    elements
        .iter()
        .map(|element| scalar_text(element, key).unwrap_or_default())
        .collect()
}

/// The text of the field `key` of `element`, or `None` when the element has
/// no such field or the field holds no scalar.
///
/// The `<<` of a YAML merge key is no field, though it reads as a null over an alias.
fn scalar_text<'a>(element: &'a NodeRef, key: &str) -> Option<&'a str> {
    let field = element
        .child(key)
        .filter(|field| field.form() != Form::Merge && field.scalar().is_some())?;
    element.doc().text().get(spelled(&field).span())
}

/// Whether the same text spells the values of `base` and `working`.
fn same_text(base: &NodeRef, working: &NodeRef) -> bool {
    if !base.aliased() && !working.aliased() {
        return base.text() == working.text();
    }
    spelled(base).text() == spelled(working).text()
}

/// The node whose text spells the value of `node`, which is the anchored one for
/// what a YAML alias or merge key copies in.
fn spelled(node: &NodeRef) -> NodeRef {
    iter::successors(Some(node.clone()), NodeRef::original)
        .last()
        .unwrap_or_else(|| node.clone())
}

#[cfg(test)]
mod tests {
    use super::{Change, NodePair, Side, TreeDiff, diff};
    use crate::doc::{
        Doc,
        json::{self, Dialect},
        ron,
    };
    use std::sync::Arc;

    /// The base side of the StructDiff board.
    const BASE: &str = r#"{
  "theme": "ermine_night",
  "editor": {"line_numbers": "absolute", "tab_width": 4},
  "panels": [
    {"role": "island", "radius": 6, "shadow": "soft"},
    {"role": "modal", "radius": 10, "shadow": "deep"}
  ],
  "keys": {"space.g": "goto_line"},
  "telemetry": false
}"#;

    /// The working side of the StructDiff board.
    const WORKING: &str = r#"{
  "theme": "ermine_night",
  "editor": {"line_numbers": "relative", "tab_width": 4},
  "panels": [
    {"role": "island", "radius": 2, "shadow": "soft"},
    {"role": "popout", "radius": 10, "shadow": "deep"}
  ],
  "keys": {"space.g": "goto_line", "space.J": "join_lines"}
}"#;

    /// A diff and the two documents its pairs belong to.
    struct Diffed {
        diff: TreeDiff,
        base: Arc<Doc>,
        working: Arc<Doc>,
    }

    impl Diffed {
        fn json(base: &str, working: &str) -> Diffed {
            let read = |text: &str| json::read("settings.json", Arc::from(text), Dialect::Json);
            Diffed::of(read(base), read(working))
        }

        fn of(base: Arc<Doc>, working: Arc<Doc>) -> Diffed {
            Diffed {
                diff: diff(&base, &working),
                base,
                working,
            }
        }

        /// The path of each node of `pair`, one path when the two agree, and
        /// `-` for a side that lacks the node.
        fn label(&self, pair: &NodePair) -> String {
            let path = |doc: &Arc<Doc>, id: Option<_>| {
                id.and_then(|id| doc.get(id))
                    .map_or_else(|| "-".to_string(), |node| node.path())
            };
            let (base, working) = (
                path(&self.base, pair.base),
                path(&self.working, pair.working),
            );
            if base == working {
                base
            } else {
                format!("{base} | {working}")
            }
        }

        /// Each pair as its label and change, indented two spaces a level.
        fn outline(&self) -> Vec<String> {
            self.diff
                .pairs
                .iter()
                .map(|pair| {
                    let indent = "  ".repeat(usize::from(pair.depth));
                    format!("{indent}{} {:?}", self.label(pair), pair.change)
                })
                .collect()
        }
    }

    /// The modal and popout items pair by role as gone and new, and the
    /// fields of the records around them pair by path.
    #[test]
    fn the_board_sides_diff_by_path_and_role() {
        let diffed = Diffed::json(BASE, WORKING);
        let diff = &diffed.diff;

        assert_eq!(
            diffed.outline(),
            [
                "$ Inside",
                "  $.theme Same",
                "  $.editor Inside",
                "    $.editor.line_numbers Value",
                "    $.editor.tab_width Same",
                "  $.panels Inside",
                "    $.panels[0] Inside",
                "      $.panels[0].role Same",
                "      $.panels[0].radius Value",
                "      $.panels[0].shadow Same",
                "    $.panels[1] | - Removed",
                "    - | $.panels[1] Added",
                "  $.keys Inside",
                "    $.keys.`space.g` Same",
                "    - | $.keys.`space.J` Added",
                "  $.telemetry | - Removed",
            ]
        );
        assert_eq!(
            (
                diff.array_keys.clone(),
                diff.added,
                diff.removed,
                diff.changed
            ),
            (vec![Arc::from("role")], 2, 2, 2)
        );
    }

    /// Fields pair by key, so a field that moved stays one row, and a field
    /// added between two others stands between them.
    #[test]
    fn a_record_pairs_its_fields_by_key() {
        let diffed = Diffed::json(r#"{"a": 1, "b": 2}"#, r#"{"b": 2, "n": 0, "a": 1}"#);

        assert_eq!(
            diffed.outline(),
            ["$ Inside", "  $.b Same", "  - | $.n Added", "  $.a Same"]
        );
    }

    /// An entry that stops being last gains a comma, and one that becomes
    /// last loses its comma, though neither value changed.
    #[test]
    fn a_comma_that_only_moved_is_reported() {
        let diffed = Diffed::json(BASE, WORKING);
        let commas: Vec<String> = diffed
            .diff
            .pairs
            .iter()
            .filter_map(|pair| Some(format!("{} {:?}", diffed.label(pair), pair.comma?)))
            .collect();

        assert_eq!(commas, ["$.keys Base", "$.keys.`space.g` Working"]);
    }

    /// An array of scalars has no key, and nor does an array with an element
    /// that is no record. A field is no key when its text repeats on either
    /// side, when it holds no scalar, or when an element lacks it. Such
    /// arrays pair their elements by index.
    #[test]
    fn an_array_with_no_shared_key_pairs_by_index() {
        let keys: Vec<Vec<Arc<str>>> = [
            ("[1, 2]", "[2, 1]"),
            (r#"[{"id": 1}, 2]"#, r#"[2, {"id": 1}]"#),
            (r#"[{"id": 1}, {"id": 1}]"#, r#"[{"id": 1}]"#),
            (r#"[{"id": 1}, {"id": 2}]"#, r#"[{"id": 2}, {"id": 2}]"#),
            (r#"[{"id": [1]}, {"id": [2]}]"#, r#"[{"id": [2]}]"#),
            (r#"[{"id": 1}, {"n": 2}]"#, r#"[{"n": 2}]"#),
        ]
        .iter()
        .map(|(base, working)| Diffed::json(base, working).diff.array_keys)
        .collect();
        let by_index = Diffed::json(
            r#"[{"id": 1}, {"id": 1}, {"id": 2}]"#,
            r#"[{"id": 2}, {"id": 1}]"#,
        );

        assert_eq!(keys, vec![Vec::<Arc<str>>::new(); 6]);
        assert_eq!(
            by_index.outline(),
            [
                "$ Inside",
                "  $[0] Inside",
                "    $[0].id Value",
                "  $[1] Same",
                "    $[1].id Same",
                "  $[2] | - Removed",
            ]
        );
    }

    /// Each key some array paired on is listed once, in the order of the
    /// arrays.
    #[test]
    fn each_array_key_is_listed_once_in_order() {
        let text = r#"{"a": [{"id": 1}], "b": [{"name": "x", "id": 2}], "c": [{"id": 3}]}"#;

        assert_eq!(
            Diffed::json(text, text).diff.array_keys,
            [Arc::<str>::from("id"), Arc::from("name")]
        );
    }

    #[test]
    fn equal_documents_are_all_same() {
        let diffed = Diffed::json(BASE, BASE);
        let diff = &diffed.diff;
        let pairs: Vec<(Change, Option<Side>)> = diff
            .pairs
            .iter()
            .map(|pair| (pair.change, pair.comma))
            .collect();

        assert_eq!(pairs, vec![(Change::Same, None); 17]);
        assert_eq!((diff.added, diff.removed, diff.changed), (0, 0, 0));
    }

    /// Two values under one tag pair their fields, and a changed tag changes
    /// the whole value it tags.
    #[test]
    fn a_tagged_value_diffs_by_its_fields() {
        let read = |text: &str| ron::read("theme.ron", Arc::from(text));
        let diffed = Diffed::of(
            read(r#"Theme(name: "a", dim: 0.5, panel: Island(radius: 2))"#),
            read(r#"Theme(name: "a", dim: 0.7, panel: Popout(radius: 2))"#),
        );

        assert_eq!(
            diffed.outline(),
            [
                "$ Inside",
                "  $.name Same",
                "  $.dim Value",
                "  $.panel Value"
            ]
        );
    }
}
