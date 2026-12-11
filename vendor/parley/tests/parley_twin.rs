//! Bit-for-bit twin gate between vendored `parley` (with bough grafts + in-memory table cache + leading `U+200E`
//! `Controls::Mark` support) and unmodified upstream `parley = "=0.11.1"` from crates.io.
mod common {
    pub(crate) mod twin;
}
use common::twin::{Case, Prop, Twin, bundled_fonts};

const SANS: &str = "Noto Sans";
const ALT: &str = "Patrick Hand";
const BRUSH: &str = "Caveat Brush";

/// Covered set: ASCII 0x20..=0x7E and Latin-1 0xA0..=0xFF without U+00AD.
fn covered() -> Vec<char> {
    (0x20u32..=0x7E)
        .chain((0xA0..=0xFF).filter(|&c| c != 0xAD))
        .map(|c| char::from_u32(c).unwrap())
        .collect()
}

/// Every string of one or two covered characters (36,290), both unprefixed and with `zgui-text-parley`'s
/// `Controls::Mark` leading `U+200E` (`\u{200e}`), across `Noto Sans` (ASCII table + harfrust fallback) and
/// `Patrick Hand`.
#[test]
fn exhaustive_pairs_plain_and_lrm() {
    let mut t = Twin::new(&bundled_fonts(), false);
    let cs = covered();
    let mut s = String::new();
    let mut lrm = String::new();
    let seg_before = parley::bough::segments();
    let ana_before = parley::bough::analyses();
    for &a in &cs {
        s.clear();
        s.push(a);
        t.check(&Case::plain(&s, SANS, 14.0, None));
        t.check(&Case::plain(&s, ALT, 14.0, None));

        lrm.clear();
        lrm.push('\u{200e}');
        lrm.push(a);
        t.check(&Case::plain(&lrm, SANS, 14.0, None));
        t.check_uniform_style_run(&lrm, SANS, 14.0, None);

        for &b in &cs {
            s.truncate(a.len_utf8());
            s.push(b);
            t.check(&Case::plain(&s, SANS, 14.0, None));

            lrm.truncate(3 + a.len_utf8());
            lrm.push(b);
            t.check(&Case::plain(&lrm, SANS, 14.0, None));
        }
    }
    let [h0, f0] = seg_before;
    let [h1, f1] = parley::bough::segments();
    let [icu0, sim0] = ana_before;
    let [icu1, sim1] = parley::bough::analyses();
    let fast_segs = f1 - f0;
    let harf_segs = h1 - h0;
    let simple_ana = sim1 - sim0;
    let icu_ana = icu1 - icu0;
    // Plain-only ASCII cases in this loop cannot exceed 95 + 95 + 95*95 = 9,215; >17,500 proves both
    // plain and leading-U+200E (`Controls::Mark`) ASCII pairs took the table shaper.
    assert!(
        fast_segs > 17_500,
        "expected >17,500 table-shaped segments (proving both plain and leading-U+200E fast paths), got fast={fast_segs} harf={harf_segs}"
    );
    assert!(
        simple_ana > icu_ana,
        "expected simple analysis to dominate covered pairs, got simple={simple_ana} icu={icu_ana}"
    );
}

#[test]
fn exhaustive_short_breaks_plain_and_lrm() {
    let mut t = Twin::new(&bundled_fonts(), false);
    let alpha: Vec<char> = "fil T1,.-/'(é%".chars().collect();
    let mut idx = vec![0usize; 5];
    let mut s = String::new();
    let mut lrm = String::new();
    for len in 1..=3 {
        idx.fill(0);
        loop {
            s.clear();
            lrm.clear();
            lrm.push('\u{200e}');
            for &i in &idx[..len] {
                s.push(alpha[i]);
                lrm.push(alpha[i]);
            }
            for width in [None, Some(1.0)] {
                t.check(&Case::plain(&s, SANS, 14.0, width));
                t.check(&Case::plain(&lrm, SANS, 14.0, width));
            }
            let mut k = 0;
            while k < len {
                idx[k] += 1;
                if idx[k] < alpha.len() {
                    break;
                }
                idx[k] = 0;
                k += 1;
            }
            if k == len {
                break;
            }
        }
    }
}

const WORDS: &[&str] = &[
    "the",
    "renderer",
    "keeps",
    "every",
    "glyph",
    "retained",
    "while",
    "streaming",
    "tokens",
    "arrive",
    "layout",
    "measures",
    "paragraphs",
    "at",
    "two",
    "widths",
    "per",
    "pass",
    "and",
    "virtualized",
    "transcripts",
    "need",
    "exact",
    "heights",
    "before",
    "mounting",
    "views",
    "fonts",
    "shape",
    "once",
    "wrapping",
    "is",
    "arithmetic",
    "over",
    "cached",
    "advances",
];

fn text_bench_paragraph(seed: usize, chars: usize, with_lrm: bool) -> (String, Vec<(usize, u8)>) {
    let (mut text, mut runs) = (String::new(), Vec::<(usize, u8)>::new());
    if with_lrm {
        text.push('\u{200e}');
    }
    let mut i = seed;
    while text.len() < chars {
        let font = match i % 11 {
            3 => 1,
            7 => 2,
            _ => 0,
        };
        if runs.last().is_none_or(|r| r.1 != font) {
            runs.push((text.len(), font));
        }
        for _ in 0..(1 + i % 4) {
            text.push_str(WORDS[(i * 7 + seed) % WORDS.len()]);
            text.push(' ');
            i += 1;
        }
    }
    (text, runs)
}

fn rich_case<'a>(text: &'a str, runs: &[(usize, u8)], width: Option<f32>) -> Case<'a> {
    let mut c = Case::plain(text, SANS, 14.0, width);
    for (k, &(start, font)) in runs.iter().enumerate() {
        let end = runs.get(k + 1).map_or(text.len(), |r| r.0);
        match font {
            1 => c.spans.push((start..end, Prop::Weight(700.0))),
            2 => c.spans.push((start..end, Prop::Family(ALT))),
            _ => {}
        }
    }
    c
}

#[test]
fn text_bench_paragraphs_plain_and_lrm() {
    let mut t = Twin::new(&bundled_fonts(), false);
    let [h0, f0] = parley::bough::segments();
    for with_lrm in [false, true] {
        for seed in 0..80 {
            let (text, runs) = text_bench_paragraph(seed, 360, with_lrm);
            for w in [Some(736.0), Some(240.0), Some(37.0), None] {
                t.check(&rich_case(&text, &runs, w));
            }
        }
    }
    let [h1, f1] = parley::bough::segments();
    assert!(
        (f1 - f0) > 50 * (h1 - h0 + 1),
        "expected rich ASCII paragraphs (plain + LRM) to take table shaping: fast={} harf={}",
        f1 - f0,
        h1 - h0
    );
}

fn rng(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn newline_then_mark(s: &str) -> bool {
    use icu_properties::props::GraphemeClusterBreak as G;
    let gcb = icu_properties::CodePointMapData::<G>::new();
    let mut prev_newline = false;
    for c in s.chars() {
        if prev_newline && matches!(gcb.get(c), G::Extend | G::SpacingMark | G::ZWJ) {
            return true;
        }
        prev_newline = matches!(
            c,
            '\n' | '\r' | '\u{B}' | '\u{C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
    }
    false
}

#[test]
fn random_mixed_scripts_bidi_cjk_emoji_and_controls() {
    // Register bundled Noto Sans + Noto Sans CJK explicitly without system fallback so font selection stays
    // deterministic across hosts when equal-rank system fallback candidates exist.
    let mut t = Twin::new(&bundled_fonts(), false);
    let pool: &[&str] = &[
        "\u{200e}",
        "\u{200f}",
        "a",
        "b",
        "f",
        "i",
        "l",
        "fi",
        "ffl",
        " ",
        "  ",
        "\t",
        "\n",
        "\r\n",
        "\u{AD}",
        "é",
        "ß",
        "Ä",
        "ñ",
        "1",
        "2",
        ",",
        ".",
        "-",
        "/",
        "(",
        ")",
        "'",
        "\"",
        "%",
        "$",
        "日本",
        "語",
        "中文",
        "שלום",
        "עברית",
        "مرحبا",
        "😀",
        "👍🏽",
        "e\u{301}",
        "\u{300}",
        "Ω",
        "Ж",
        "δ",
        "\u{200B}",
        "\u{A0}",
        "\u{2028}",
        "\u{200D}",
        "\u{200C}",
        "\u{FE0F}",
        "word",
        "Order #1042",
        "Hello",
    ];
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..2500 {
        let n = 1 + rng(&mut seed) as usize % 20;
        let mut s = String::new();
        for _ in 0..n {
            s.push_str(pool[rng(&mut seed) as usize % pool.len()]);
        }
        if newline_then_mark(&s) {
            continue;
        }
        let w = match rng(&mut seed) % 3 {
            0 => None,
            1 => Some(80.0),
            _ => Some(300.0),
        };
        t.check(&Case::plain(&s, SANS, 14.0, w));
    }
}

#[test]
fn style_variants_and_font_stacks_plain_and_lrm() {
    let mut t = Twin::new(&bundled_fonts(), false);
    let raw_texts = [
        "office affinity fly",
        "12,345 req/s",
        "The quick brown fox jumps",
        "Ünïcödé façade",
        "a-b c/d (e) 'f'",
        " leading and trailing  ",
    ];
    for raw in raw_texts {
        let lrm = format!("\u{200e}{raw}");
        for s in [raw, lrm.as_str()] {
            let base = Case::plain(s, SANS, 14.0, Some(90.0));
            let variants: Vec<Vec<Prop>> = vec![
                vec![Prop::Features("'liga' 0")],
                vec![Prop::Features("'kern' 0")],
                vec![Prop::Locale("tr")],
                vec![Prop::Locale("en-US")],
                vec![Prop::LetterSpacing(1.5)],
                vec![Prop::WordSpacing(3.0)],
                vec![Prop::Size(9.5)],
                vec![Prop::Size(33.0)],
                vec![Prop::Weight(700.0)],
                vec![Prop::Family(ALT)],
                vec![Prop::Family(BRUSH)],
                vec![Prop::Families("'Nonexistent Face', 'Noto Sans'")],
                vec![Prop::Families("'Patrick Hand', 'Noto Sans'")],
                vec![Prop::Families("'Noto Sans CJK SC', 'Noto Sans'")],
            ];
            for v in variants {
                let mut c = base.clone();
                c.defaults.extend(v);
                t.check(&c);
            }
            t.check_uniform_style_run(s, SANS, 14.0, Some(90.0));
            t.check_uniform_style_run(s, ALT, 14.0, None);
        }
    }
    // Degenerate style boundary right after leading U+200E (0..3 vs 3..end).
    let s = "\u{200e}Order 1042";
    let mut c = Case::plain(s, SANS, 14.0, Some(120.0));
    c.spans.push((3..s.len(), Prop::Family(ALT)));
    t.check(&c);
}

#[test]
fn retext_sequences_plain_and_lrm() {
    let mut t = Twin::new(&bundled_fonts(), false);
    let mut seqs: Vec<(f32, Option<f32>, Vec<String>)> = vec![
        (
            12.0,
            None,
            (0..150)
                .map(|z| format!("Order #{z:04} - {:.2} ms", (z * 37) as f64 / 10.0))
                .collect(),
        ),
        (
            13.0,
            Some(90.0),
            (0..150u32)
                .map(|n| format!("\u{200e}{n} messages ready"))
                .collect(),
        ),
    ];
    let pool = [
        "\u{200e}", "a", "fi", " ", "é", "1", ".", "-", "(", ")", "%", "日本", "\n", "\t", "שלום",
    ];
    let mut seed = 0x1234_5678_9ABC_DEF1u64;
    let mut rnd = Vec::new();
    for _ in 0..200 {
        let n = 1 + rng(&mut seed) as usize % 10;
        rnd.push(
            (0..n)
                .map(|_| pool[rng(&mut seed) as usize % pool.len()])
                .collect(),
        );
    }
    seqs.push((14.0, Some(60.0), rnd));

    let (mut hits, mut misses) = (0u64, 0u64);
    for (size, width, texts) in &seqs {
        let first = Case::plain(&texts[0], SANS, *size, *width);
        let mut l = t.g.layout(&first);
        for s in &texts[1..] {
            let c = Case::plain(s, SANS, *size, *width);
            if l.retext(&mut t.g.lcx, s) {
                hits += 1;
                l.break_all_lines(c.width);
                l.align(parley::Alignment::Start, parley::AlignmentOptions::default());
            } else {
                misses += 1;
                l = t.g.layout(&c);
            }
            let (g, u) = (common::twin::grafted::dump(&l), t.u.dump(&c));
            assert_eq!(g, u, "retext to {s:?} (size {size}, width {width:?})");
            t.cases += 1;
        }
    }
    assert!(
        hits >= 250 && misses > 0,
        "expected both retext hits (plain + LRM) and fallback rebuilds: hits={hits}, misses={misses}"
    );
}

#[test]
fn multi_span_line_height_across_builders() {
    let mut t = Twin::new(&bundled_fonts(), false);
    for text in ["Hello world", "\u{200e}Hello world"] {
        let prefix = if text.starts_with('\u{200e}') { 3 } else { 0 };
        // Multi-span RangedBuilder with differing line_height across runs of one Item.
        let mut c = Case::plain(text, SANS, 14.0, Some(60.0));
        c.defaults.push(Prop::LineHeightRelative(1.2));
        c.spans
            .push((prefix + 6..text.len(), Prop::LineHeightRelative(2.5)));
        t.check(&c);

        // Multi-font + multi-line-height spans in one Item (ending back on the default style).
        let mut c2 = Case::plain(text, SANS, 14.0, None);
        c2.defaults.push(Prop::LineHeightAbsolute(18.0));
        c2.spans
            .push((prefix + 3..prefix + 8, Prop::Family(ALT)));
        c2.spans
            .push((prefix + 3..prefix + 8, Prop::LineHeightAbsolute(32.0)));
        t.check(&c2);

        // Multi-run StyleRunBuilder with differing line_height values.
        t.check_style_runs(
            text,
            SANS,
            &[
                (14.0, 1.2, 0..prefix + 5),
                (14.0, 2.2, prefix + 5..text.len()),
            ],
            Some(80.0),
        );
    }
}

fn replace_ttf_table(mut font: Vec<u8>, target_tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let num_tables = u16::from_be_bytes([font[4], font[5]]) as usize;
    while font.len() % 4 != 0 {
        font.push(0);
    }
    let new_off = font.len() as u32;
    let new_len = payload.len() as u32;
    font.extend_from_slice(payload);
    while font.len() % 4 != 0 {
        font.push(0);
    }
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        if &font[rec..rec + 4] == target_tag {
            font[rec + 8..rec + 12].copy_from_slice(&new_off.to_be_bytes());
            font[rec + 12..rec + 16].copy_from_slice(&new_len.to_be_bytes());
            return font;
        }
    }
    panic!("table {:?} not found", core::str::from_utf8(target_tag));
}

fn build_gpos_pair_value2(first_gid: u16, second_gid: u16, second_x_advance_delta: i16) -> Vec<u8> {
    fn push16(b: &mut Vec<u8>, v: u16) {
        b.extend_from_slice(&v.to_be_bytes());
    }
    let mut b = Vec::new();
    // GPOS v1.0 header (10 bytes): ScriptList=10, FeatureList=30, LookupList=44
    for v in [1, 0, 10, 30, 44] {
        push16(&mut b, v);
    }
    // ScriptList at 10 (20 bytes): 1 script ('DFLT' -> +8), LangSys at +4 -> feature [0]
    push16(&mut b, 1);
    b.extend_from_slice(b"DFLT");
    for v in [8, 4, 0, 0, 0xFFFF, 1, 0] {
        push16(&mut b, v);
    }
    // FeatureList at 30 (14 bytes): 1 feature ('kern' -> +8), lookup [0]
    push16(&mut b, 1);
    b.extend_from_slice(b"kern");
    for v in [8, 0, 1, 0] {
        push16(&mut b, v);
    }
    // LookupList at 44 (12 bytes): 1 lookup at +4; Lookup 0 at 48: type=2, flag=0, subTableCount=1, subtable at +8 (56)
    for v in [1, 4, 2, 0, 1, 8] {
        push16(&mut b, v);
    }
    // PairPosFormat1 at 56: format=1, coverageOffset=18 (->74), valueFormat1=0, valueFormat2=0x0004 (XAdvance), pairSetCount=1, pairSetOffsets=[12] (->68)
    for v in [1, 18, 0, 0x0004, 1, 12] {
        push16(&mut b, v);
    }
    // PairSet at 68 (6 bytes) + CoverageFormat1 at 74 (6 bytes)
    for v in [1, second_gid, second_x_advance_delta as u16, 1, 1, first_gid] {
        push16(&mut b, v);
    }
    b
}

#[test]
fn gpos_post_hide_default_ignorable_space_on_leading_lrm() {
    // In NotoSans-Regular.ttf: ' ' -> gid 3, 'A' -> gid 36, U+200E -> gid 1532.
    // 1. GPOS runs *before* `hide_default_ignorables`, so a GPOS Pair rule on `(space_gid=3, A=36)` fires
    //    on `" A B"` while leaving `"\u{200e}A B"` untouched.
    // 2. Conversely, a GPOS Pair rule directly covering `lrm_gid=1532` (`(1532, 36)`) DOES fire on
    //    `"\u{200e}A B"`, so `compute_lrm_inert` must reject `lrm_inert` and fall back to harfrust.
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let raw = std::fs::read(format!("{root}/preview/fonts/NotoSans-Regular.ttf")).unwrap();
    for first_gid in [3u16, 1532u16] {
        let gpos = build_gpos_pair_value2(first_gid, 36, 240);
        let mutated = replace_ttf_table(raw.clone(), b"GPOS", &gpos);
        let mut t = Twin::new(&[mutated], false);
        t.check(&Case::plain("A B", SANS, 18.0, None));
        t.check(&Case::plain(" A B", SANS, 18.0, None));
        t.check(&Case::plain("\u{200e}A B", SANS, 18.0, None));
    }
}
