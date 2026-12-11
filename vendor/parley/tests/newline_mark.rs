//! A hard line break followed by a combining mark ("a\n\u{300}b": Enter, then an accent).
mod common {
    pub(crate) mod twin;
}
use common::twin::{Case, bundled_fonts, grafted};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};

const SANS: &str = "Noto Sans";

fn is_newline(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_mark(c: char) -> bool {
    GeneralCategoryGroup::Mark.contains(CodePointMapData::<GeneralCategory>::new().get(c))
}

const CASES: &[(&str, usize)] = &[
    ("a\n\u{300}b", 2),
    ("a\r\n\u{300}b", 3),
    ("\n\u{300}", 2),
    ("a\n\u{300}\u{301}b", 2),
    ("\u{5E9}\u{5DC}\u{5D5}\u{5DD}\n\u{5B0}\u{5D0}", 2),
    ("x\u{2028}\u{300}y", 2),
    ("a\n\u{300}\n\u{301}b\n", 4),
    ("a\n\u{200D}b", 2),
    ("a\n\u{200C}b", 2),
    ("a\n\u{FE0F}b", 2),
    ("a\n\u{20DD}b", 2),
    ("a\r\u{300}b", 2),
    ("a\u{B}\u{300}b", 1),
    ("a\u{C}\u{300}b", 1),
    ("a\u{85}\u{300}b", 1),
    ("a\u{2029}\u{300}b", 2),
];

#[test]
fn newline_then_mark() {
    let mut g = grafted::Eng::new(&bundled_fonts(), true);
    for &(text, lines) in CASES {
        for width in [None, Some(1.0), Some(300.0)] {
            let c = Case::plain(text, SANS, 14.0, width);
            let l = g.layout(&c);
            let ctx = format!("{text:?} at {width:?}");
            assert_eq!(l.len(), lines, "{ctx}: line count");
            let bare: String = text.chars().filter(|&c| !is_mark(c)).collect();
            assert_eq!(
                g.layout(&Case::plain(&bare, SANS, 14.0, width)).len(),
                lines,
                "{ctx}: without marks"
            );

            let mut clusters = Vec::new();
            let mut hard = 0;
            for (li, line) in l.lines().enumerate() {
                for run in line.runs() {
                    for cl in run.clusters() {
                        let r = cl.text_range();
                        assert!(!r.is_empty(), "{ctx}: empty cluster");
                        assert!(
                            line.text_range().start <= r.start && r.end <= line.text_range().end,
                            "{ctx}: cluster {r:?} outside line {li}"
                        );
                        if is_newline(cl.source_char()) {
                            assert!(
                                cl.glyphs().count() == 0 && !cl.is_ligature_start(),
                                "{ctx}: newline cluster {r:?} holds glyphs"
                            );
                        }
                        hard += cl.is_hard_line_break() as usize;
                        clusters.push((r, li));
                    }
                }
            }
            assert_eq!(lines, hard + 1, "{ctx}: lines = hard breaks + 1");
            let mut newline_line = None;
            for (i, ch) in text.char_indices() {
                let hits: Vec<_> = clusters
                    .iter()
                    .filter(|(r, _)| r.start <= i && i < r.end)
                    .collect();
                assert_eq!(
                    hits.len(),
                    1,
                    "{ctx}: char {ch:?} at {i} in {} clusters",
                    hits.len()
                );
                let (r, li) = hits[0];
                assert!(
                    r.end == i + ch.len_utf8() || !is_newline(ch),
                    "{ctx}: newline {i} shares cluster {r:?}"
                );
                if is_newline(ch) {
                    newline_line = Some(*li);
                } else if is_mark(ch) {
                    if let Some(nl) = newline_line {
                        assert!(*li > nl, "{ctx}: mark at {i} on the newline's line {nl}");
                    }
                }
            }
        }
    }
}

#[test]
fn newline_then_mark_at_every_offset() {
    let mut g = grafted::Eng::new(&bundled_fonts(), true);
    for brk in ["\n", "\r\n", "\u{2028}", "\u{85}"] {
        for offset in (0..140).step_by(3) {
            for tail in ["", "b", "bcdefghijklmnopqrstuvwxyz"] {
                let text = format!(
                    "{}{brk}\u{300}{tail}",
                    "α".repeat(offset / 2) + &"x".repeat(offset % 2)
                );
                let l = g.layout(&Case::plain(&text, SANS, 14.0, None));
                let mark = text.find('\u{300}').unwrap();
                for line in l.lines() {
                    for run in line.runs() {
                        for cl in run.clusters() {
                            if is_newline(cl.source_char()) {
                                assert!(
                                    cl.glyphs().count() == 0 && !cl.is_ligature_start(),
                                    "{text:?}: newline cluster holds glyphs"
                                );
                            }
                            if cl.text_range().start == mark {
                                assert!(
                                    cl.glyphs().count() > 0,
                                    "{text:?}: the mark draws nothing"
                                );
                            }
                        }
                    }
                }
                let lines = if brk == "\u{85}" {
                    1
                } else {
                    brk.chars().count() + 1
                };
                assert_eq!(l.len(), lines, "{text:?}");
            }
        }
    }
}

#[test]
fn many_newline_marks_in_constant_stack() {
    let fonts = bundled_fonts();
    let t = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(move || {
            let mut g = grafted::Eng::new(&fonts, false);
            let text = "\n\u{300}".repeat(20_000);
            g.layout(&Case::plain(&text, SANS, 14.0, None)).len()
        })
        .unwrap();
    assert_eq!(
        t.join().expect("laid out without overflowing the stack"),
        20_001,
        "20,000 newline+mark pairs must lay out in constant stack"
    );
}
