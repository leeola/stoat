//! The Kit blocks of the draft spec, each a query the parser must read clean
//! and print back to a fixed point.
//!
//! The spec's code blocks are the only corpus the language has. A block that
//! fails here names a parser fault, and the parser takes the fix. Each block
//! stays byte for byte as the spec writes it.

use stoat_kit::{
    check,
    syntax::{format, parser},
};

/// Each Kit block of the spec by name, the lines between its fences.
const CORPUS: &[(&str, &str)] = &[
    ("options_file", include_str!("corpus/options_file.kit")),
    ("options_source", include_str!("corpus/options_source.kit")),
    ("options_join", include_str!("corpus/options_join.kit")),
    ("chain", include_str!("corpus/chain.kit")),
    ("r01", include_str!("corpus/r01.kit")),
    ("r02", include_str!("corpus/r02.kit")),
    ("r03", include_str!("corpus/r03.kit")),
    ("r04", include_str!("corpus/r04.kit")),
    ("r05", include_str!("corpus/r05.kit")),
    ("r06", include_str!("corpus/r06.kit")),
    ("r07", include_str!("corpus/r07.kit")),
    ("r08", include_str!("corpus/r08.kit")),
    ("r09", include_str!("corpus/r09.kit")),
    ("r10", include_str!("corpus/r10.kit")),
    ("r11", include_str!("corpus/r11.kit")),
    ("r12", include_str!("corpus/r12.kit")),
    ("r13", include_str!("corpus/r13.kit")),
    ("r14", include_str!("corpus/r14.kit")),
    ("r15", include_str!("corpus/r15.kit")),
    ("r16", include_str!("corpus/r16.kit")),
    ("r17", include_str!("corpus/r17.kit")),
    ("r18", include_str!("corpus/r18.kit")),
    ("r19", include_str!("corpus/r19.kit")),
    ("r20", include_str!("corpus/r20.kit")),
    ("r21", include_str!("corpus/r21.kit")),
    ("r22", include_str!("corpus/r22.kit")),
    ("r23", include_str!("corpus/r23.kit")),
    ("r24", include_str!("corpus/r24.kit")),
    ("r25", include_str!("corpus/r25.kit")),
    ("m01", include_str!("corpus/m01.kit")),
    ("m02", include_str!("corpus/m02.kit")),
    ("m03", include_str!("corpus/m03.kit")),
    ("m04", include_str!("corpus/m04.kit")),
    ("m05", include_str!("corpus/m05.kit")),
    ("m06", include_str!("corpus/m06.kit")),
    ("m07", include_str!("corpus/m07.kit")),
    ("m08", include_str!("corpus/m08.kit")),
    ("m09", include_str!("corpus/m09.kit")),
    ("m10", include_str!("corpus/m10.kit")),
    ("m11", include_str!("corpus/m11.kit")),
    ("m12", include_str!("corpus/m12.kit")),
    ("m13", include_str!("corpus/m13.kit")),
    ("m14a", include_str!("corpus/m14a.kit")),
    ("m14b", include_str!("corpus/m14b.kit")),
    ("m14c", include_str!("corpus/m14c.kit")),
    ("m16", include_str!("corpus/m16.kit")),
    ("m17", include_str!("corpus/m17.kit")),
    ("m18a", include_str!("corpus/m18a.kit")),
    ("m18b", include_str!("corpus/m18b.kit")),
    ("m18c", include_str!("corpus/m18c.kit")),
    ("m19a", include_str!("corpus/m19a.kit")),
    ("m19b", include_str!("corpus/m19b.kit")),
    ("m19c", include_str!("corpus/m19c.kit")),
    ("m19d", include_str!("corpus/m19d.kit")),
    ("m20", include_str!("corpus/m20.kit")),
    ("m21", include_str!("corpus/m21.kit")),
    ("m22", include_str!("corpus/m22.kit")),
    ("m23", include_str!("corpus/m23.kit")),
    ("m24", include_str!("corpus/m24.kit")),
    ("m25", include_str!("corpus/m25.kit")),
    ("m26", include_str!("corpus/m26.kit")),
    ("m27", include_str!("corpus/m27.kit")),
];

#[test]
fn every_spec_block_parses_clean() {
    let failing: Vec<&str> = CORPUS
        .iter()
        .filter(|(_, text)| !parser::parse(text).diagnostics.is_empty())
        .map(|(name, _)| *name)
        .collect();

    assert_eq!(failing, Vec::<&str>::new());
}

#[test]
fn printing_reaches_a_fixed_point() {
    let failing: Vec<&str> = CORPUS
        .iter()
        .filter(|(_, text)| {
            let once = parser::parse(text).node.to_string();
            let twice = parser::parse(&once);
            twice.node.to_string() != once || !twice.diagnostics.is_empty()
        })
        .map(|(name, _)| *name)
        .collect();

    assert_eq!(failing, Vec::<&str>::new());
}

/// Each block formats, its formatted text reads as the same query, and the
/// formatted text formats to itself.
#[test]
fn formatting_keeps_the_meaning_and_is_stable() {
    let printed = |text: &str| parser::parse(text).node.to_string();
    let failing: Vec<&str> = CORPUS
        .iter()
        .filter(|(_, text)| {
            let Ok(formatted) = format::format(text) else {
                return true;
            };
            printed(&formatted) != printed(text)
                || format::format(&formatted) != Ok(formatted.clone())
        })
        .map(|(name, _)| *name)
        .collect();

    assert_eq!(failing, Vec::<&str>::new());
}

/// Each block checks clean but m19a, whose `set` after a `group` its text
/// alone refuses. The spec's other refusals need the data.
#[test]
fn the_corpus_checks_clean_but_for_its_one_static_refusal() {
    let refused: Vec<(&str, Vec<&str>)> = CORPUS
        .iter()
        .map(|(name, text)| {
            let codes = check::check(text)
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect();
            (*name, codes)
        })
        .filter(|(_, codes): &(&str, Vec<&str>)| !codes.is_empty())
        .collect();

    assert_eq!(refused, vec![("m19a", vec!["E-provenance"])]);
}
