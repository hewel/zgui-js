//! The parley twin: the vendored, grafted parley (`parley`) and unmodified upstream parley 0.11.1 from crates.io
//! (`parley_upstream`) driven by the same code on the same input. A graft is correct when every dump is equal:
//! layout size, every line (range, break reason, metrics, offset), every item (run font/size/range/direction,
//! offset, baseline, advance), every glyph (id, x, y, advance as f32 bits) and every cluster (range, advance,
//! boundary and ligature flags).
#![allow(
    dead_code,
    unreachable_pub,
    reason = "shared twin harness across parley integration tests"
)]

use std::fmt::Write;
use std::ops::Range;

/// A style property applied to a byte range (or, with `0..usize::MAX`, as the default).
#[derive(Clone, Debug)]
pub enum Prop {
    Family(&'static str),
    /// A CSS font-family list (`"'Webdings', 'Noto Sans'"`).
    Families(&'static str),
    Size(f32),
    Weight(f32),
    LetterSpacing(f32),
    WordSpacing(f32),
    LineHeightRelative(f32),
    LineHeightAbsolute(f32),
    /// Font variations as a CSS source string (`"'wght' 700"`).
    Variations(&'static str),
    /// Font features as a CSS source string (`"'liga' 0"`).
    Features(&'static str),
    Locale(&'static str),
}

#[derive(Clone, Debug)]
pub struct Case<'a> {
    pub text: &'a str,
    pub defaults: Vec<Prop>,
    pub spans: Vec<(Range<usize>, Prop)>,
    pub width: Option<f32>,
}

impl<'a> Case<'a> {
    pub fn plain(text: &'a str, family: &'static str, size: f32, width: Option<f32>) -> Self {
        Self {
            text,
            defaults: vec![Prop::Family(family), Prop::Size(size)],
            spans: vec![],
            width,
        }
    }
}

macro_rules! engine {
    ($m:ident, $p:ident) => {
        pub mod $m {
            use super::{Case, Prop};
            use std::borrow::Cow;
            use std::fmt::Write;
            use std::sync::Arc;
            use $p as parley;
            use parley::fontique::{Blob, Collection, CollectionOptions, SourceCache};
            use parley::{
                Alignment, AlignmentOptions, FontContext, FontFamily, FontFamilyName, Layout,
                LayoutContext, PositionedLayoutItem, StyleProperty, TextStyle,
            };

            pub struct Eng {
                pub fcx: FontContext,
                pub lcx: LayoutContext<()>,
            }

            impl Eng {
                /// `fonts`: font files registered in order; `system`: also discover the system's fonts (fallback).
                pub fn new(fonts: &[Vec<u8>], system: bool) -> Self {
                    let mut fcx = FontContext {
                        collection: Collection::new(CollectionOptions {
                            shared: false,
                            system_fonts: system,
                        }),
                        source_cache: SourceCache::default(),
                    };
                    for f in fonts {
                        fcx.collection
                            .register_fonts(Blob::new(Arc::new(f.clone())), None);
                    }
                    Self {
                        fcx,
                        lcx: LayoutContext::new(),
                    }
                }

                fn prop(p: &Prop) -> StyleProperty<'static, ()> {
                    match p {
                        Prop::Family(f) => StyleProperty::FontFamily(FontFamily::named(f)),
                        Prop::Families(f) => {
                            StyleProperty::FontFamily(FontFamily::Source((*f).into()))
                        }
                        Prop::Size(s) => StyleProperty::FontSize(*s),
                        Prop::Weight(w) => StyleProperty::FontWeight(parley::FontWeight::new(*w)),
                        Prop::LetterSpacing(v) => StyleProperty::LetterSpacing(*v),
                        Prop::WordSpacing(v) => StyleProperty::WordSpacing(*v),
                        Prop::LineHeightRelative(v) => {
                            StyleProperty::LineHeight(parley::LineHeight::FontSizeRelative(*v))
                        }
                        Prop::LineHeightAbsolute(v) => {
                            StyleProperty::LineHeight(parley::LineHeight::Absolute(*v))
                        }
                        Prop::Variations(s) => StyleProperty::FontVariations(
                            parley::FontVariations::Source((*s).into()),
                        ),
                        Prop::Features(s) => {
                            StyleProperty::FontFeatures(parley::FontFeatures::Source((*s).into()))
                        }
                        Prop::Locale(l) => {
                            StyleProperty::Locale(Some(l.parse().expect("valid BCP-47 locale")))
                        }
                    }
                }

                pub fn layout(&mut self, c: &Case<'_>) -> Layout<()> {
                    let mut b = self.lcx.ranged_builder(&mut self.fcx, c.text, 1.0, true);
                    for p in &c.defaults {
                        b.push_default(Self::prop(p));
                    }
                    for (r, p) in &c.spans {
                        b.push(Self::prop(p), r.clone());
                    }
                    let mut l: Layout<()> = b.build(c.text);
                    l.break_all_lines(c.width);
                    l.align(Alignment::Start, AlignmentOptions::default());
                    l
                }

                /// Mirrors `zgui-text-parley`'s `uniform_layout` (`StyleRunBuilder` single-style path).
                pub fn layout_uniform_style_run(
                    &mut self,
                    text: &str,
                    family: &'static str,
                    size: f32,
                    width: Option<f32>,
                ) -> Layout<()> {
                    let names = [FontFamilyName::Named(Cow::Borrowed(family))];
                    let mut b = self.lcx.style_run_builder(&mut self.fcx, text, 1.0, true);
                    let style = TextStyle {
                        font_family: FontFamily::List(Cow::Borrowed(&names)),
                        font_size: size,
                        ..TextStyle::default()
                    };
                    let idx = b.push_style(style);
                    b.push_style_run(idx, 0..text.len());
                    let mut l = b.build(text);
                    l.break_all_lines(width);
                    l.align(Alignment::Start, AlignmentOptions::default());
                    l
                }

                /// Drives `StyleRunBuilder` with arbitrary `(font_size, line_height_rel, range)` runs (including empty `0..0` runs).
                pub fn layout_style_runs(
                    &mut self,
                    text: &str,
                    family: &'static str,
                    runs: &[(f32, f32, std::ops::Range<usize>)],
                    width: Option<f32>,
                ) -> Layout<()> {
                    let names = [FontFamilyName::Named(Cow::Borrowed(family))];
                    let mut b = self.lcx.style_run_builder(&mut self.fcx, text, 1.0, true);
                    for (size, lh_rel, range) in runs {
                        let style = TextStyle {
                            font_family: FontFamily::List(Cow::Borrowed(&names)),
                            font_size: *size,
                            line_height: parley::LineHeight::FontSizeRelative(*lh_rel),
                            ..TextStyle::default()
                        };
                        let idx = b.push_style(style);
                        b.push_style_run(idx, range.clone());
                    }
                    let mut l = b.build(text);
                    l.break_all_lines(width);
                    l.align(Alignment::Start, AlignmentOptions::default());
                    l
                }

                pub fn dump(&mut self, c: &Case<'_>) -> String {
                    let l = self.layout(c);
                    dump(&l)
                }
            }

            /// A font's identity independent of its collection (blob ids are per-process counters).
            fn fingerprint(d: &[u8]) -> u64 {
                let mut h = d.len() as u64;
                for &b in d.iter().step_by(97).take(4096) {
                    h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
                }
                h
            }

            pub fn dump(l: &Layout<()>) -> String {
                let b = |v: f32| v.to_bits();
                let mut o = String::new();
                let widths = l.calculate_content_widths();
                let _ = writeln!(
                    o,
                    "layout w {:x} fw {:x} h {:x} min {:x} max {:x} rtl {} lines {}",
                    b(l.width()),
                    b(l.full_width()),
                    b(l.height()),
                    b(widths.min),
                    b(widths.max),
                    l.is_rtl() as u8,
                    l.len()
                );
                for (li, line) in l.lines().enumerate() {
                    let m = line.metrics();
                    let _ = writeln!(
                        o,
                        "line {li} {:?} {:?} asc {:x} desc {:x} lead {:x} lh {:x} base {:x} off {:x} adv {:x} ta {:x} min {:x} max {:x}",
                        line.text_range(),
                        line.break_reason(),
                        b(m.ascent),
                        b(m.descent),
                        b(m.leading),
                        b(m.line_height),
                        b(m.baseline),
                        b(m.offset),
                        b(m.advance),
                        b(m.trailing_whitespace),
                        b(m.inline_min_coord),
                        b(m.inline_max_coord)
                    );
                    for item in line.items() {
                        match item {
                            PositionedLayoutItem::GlyphRun(gr) => {
                                let run = gr.run();
                                let _ = writeln!(
                                    o,
                                    "  run font {} idx {} size {:x} coords {:?} text {:?} rtl {} off {:x} base {:x} adv {:x}",
                                    fingerprint(run.font().data.as_ref()),
                                    run.font().index,
                                    b(run.font_size()),
                                    run.normalized_coords(),
                                    run.text_range(),
                                    run.is_rtl(),
                                    b(gr.offset()),
                                    b(gr.baseline()),
                                    b(gr.advance())
                                );
                                for g in gr.positioned_glyphs() {
                                    let _ = writeln!(
                                        o,
                                        "    g {} x {:x} y {:x} a {:x} s {}",
                                        g.id,
                                        b(g.x),
                                        b(g.y),
                                        b(g.advance),
                                        g.style_index()
                                    );
                                }
                                for cl in run.clusters() {
                                    let _ = writeln!(
                                        o,
                                        "    c {:?} a {:x} wb {} soft {} hard {} ls {} lc {} sp {} n {}",
                                        cl.text_range(),
                                        b(cl.advance()),
                                        cl.is_word_boundary() as u8,
                                        cl.is_soft_line_break() as u8,
                                        cl.is_hard_line_break() as u8,
                                        cl.is_ligature_start() as u8,
                                        cl.is_ligature_continuation() as u8,
                                        cl.is_space_or_nbsp() as u8,
                                        cl.glyphs().count()
                                    );
                                }
                            }
                            PositionedLayoutItem::InlineBox(ib) => {
                                let _ = writeln!(
                                    o,
                                    "  box {} x {:x} y {:x} w {:x} h {:x}",
                                    ib.id,
                                    b(ib.x),
                                    b(ib.y),
                                    b(ib.width),
                                    b(ib.height)
                                );
                            }
                        }
                    }
                }
                o
            }
        }
    };
}

engine!(grafted, parley);
engine!(upstream, parley_upstream);

/// Both engines over the same fonts.
pub struct Twin {
    pub g: grafted::Eng,
    pub u: upstream::Eng,
    pub cases: u64,
}

impl Twin {
    pub fn new(fonts: &[Vec<u8>], system: bool) -> Self {
        Self {
            g: grafted::Eng::new(fonts, system),
            u: upstream::Eng::new(fonts, system),
            cases: 0,
        }
    }

    /// Panics with the first differing line when the grafted layout differs from upstream's.
    pub fn check(&mut self, c: &Case<'_>) {
        let (g, u) = (self.g.dump(c), self.u.dump(c));
        self.cases += 1;
        if g != u {
            let mut msg = String::new();
            for (i, (a, b)) in g.lines().zip(u.lines()).enumerate() {
                if a != b {
                    let _ = writeln!(msg, "line {i}:\n  grafted:  {a}\n  upstream: {b}");
                    break;
                }
            }
            if msg.is_empty() {
                let _ = writeln!(
                    msg,
                    "dumps differ in length ({} vs {} lines)",
                    g.lines().count(),
                    u.lines().count()
                );
            }
            panic!("grafted parley != upstream on {c:?}\n{msg}");
        }
    }

    pub fn check_uniform_style_run(
        &mut self,
        text: &str,
        family: &'static str,
        size: f32,
        width: Option<f32>,
    ) {
        let gl = self.g.layout_uniform_style_run(text, family, size, width);
        let ul = self.u.layout_uniform_style_run(text, family, size, width);
        let (g, u) = (grafted::dump(&gl), upstream::dump(&ul));
        self.cases += 1;
        assert_eq!(
            g, u,
            "uniform style_run_builder mismatch on {text:?} ({family}, {size}, {width:?})"
        );
    }

    pub fn check_style_runs(
        &mut self,
        text: &str,
        family: &'static str,
        runs: &[(f32, f32, Range<usize>)],
        width: Option<f32>,
    ) {
        let gl = self.g.layout_style_runs(text, family, runs, width);
        let ul = self.u.layout_style_runs(text, family, runs, width);
        let (g, u) = (grafted::dump(&gl), upstream::dump(&ul));
        self.cases += 1;
        assert_eq!(
            g, u,
            "style_run_builder mismatch on {text:?} ({family}, {runs:?}, {width:?})"
        );
    }
}

/// Shipped Latin + display + CJK fonts in the repository, deterministic across all hosts.
pub fn bundled_fonts() -> Vec<Vec<u8>> {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    [
        "preview/fonts/NotoSans-Regular.ttf",
        "tools/arch-fonts/PatrickHand-Regular.ttf",
        "tools/arch-fonts/CaveatBrush-Regular.ttf",
        "preview/fonts/NotoSansCJKsc-Regular.otf",
    ]
    .into_iter()
    .map(|rel| {
        let path = format!("{root}/{rel}");
        std::fs::read(&path).unwrap_or_else(|e| panic!("missing bundled test font {path}: {e}"))
    })
    .collect()
}
