// Copyright 2026 the bough authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Graft 1: the shaping fast path. A font segment of an item that harfrust would shape left to right with the
//! default features, no language and the Latin script is shaped by bough's table instead when the table accepts
//! the text (every codepoint covered, no trigger pair, optional leading U+200E). The result is the same glyph stream
//! harfrust produces (gate: `tests/parley_twin.rs`), fed to the same cluster code (`LayoutData::push_shaped_run`).
//! Anything else goes to harfrust.
//!
//! The table is a pure function of the font's bytes and its variation instance, cached per font blob, face index and
//! user-space variation settings in memory (never touching disk or environment variables).

use std::prelude::rust_2024::*;

use super::script::{SimpleScript, font_instance_key};
use super::shape::{GlyphRun, Shaper};
use crate::layout::data::ShapedGlyph;

struct Entry {
    blob: u64,
    index: u32,
    vars: Vec<([u8; 4], f32)>,
    /// `None`: the font has no simple-script model (the segment goes to harfrust).
    shaper: Option<std::sync::Arc<Shaper>>,
    /// The instance's normalized coordinates, as harfrust computes them (the run records them).
    coords: Vec<harfrust::NormalizedCoord>,
}

struct ShaperCache {
    entries: Vec<(u64, usize, u32, Option<std::sync::Arc<Shaper>>)>,
    next: usize,
}

impl ShaperCache {
    const CAP: usize = 64;
}

pub(super) fn cached_shaper(
    data: &[u8],
    face_index: u32,
    coords: &[([u8; 4], f32)],
) -> Option<std::sync::Arc<Shaper>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ShaperCache>> = std::sync::OnceLock::new();
    let key = font_instance_key(data, face_index, coords);
    let len = data.len();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(ShaperCache { entries: Vec::new(), next: 0 }));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.entries.iter().find(|e| e.0 == key && e.1 == len && e.2 == face_index) {
            return hit.3.clone();
        }
    }
    let built = SimpleScript::build_instance(data, face_index, coords)
        .map(|s| std::sync::Arc::new(Shaper::new(s)));
    if let Ok(mut guard) = cache.lock() {
        if let Some(existing) = guard.entries.iter().find(|e| e.0 == key && e.1 == len && e.2 == face_index) {
            return existing.3.clone();
        }
        let entry = (key, len, face_index, built.clone());
        if guard.entries.len() < ShaperCache::CAP {
            guard.entries.push(entry);
        } else {
            let slot = guard.next;
            guard.entries[slot] = entry;
            guard.next = (slot + 1) % ShaperCache::CAP;
        }
    }
    built
}

#[derive(Default)]
pub(crate) struct FastShaper {
    tables: Vec<Entry>,
    /// Per `(entry, size.to_bits())`: `(aat_track, leading_lrm_glyph)`.
    tracks: Vec<(usize, u32, i32, Option<(u16, i32)>)>,
    run: GlyphRun,
    /// Index of the entry used by the last successful `shape`, its tracking, and its leading `U+200E` glyph.
    last: usize,
    track: i32,
    leading_lrm: Option<(u16, i32)>,
    /// Graft 5: one shaped run per font segment of a simple build `(glyph_run, entry, tracking, leading_lrm)`.
    segs: Vec<(GlyphRun, usize, i32, Option<(u16, i32)>)>,
}

/// Whether every character of a text can be in a table's covered set: ASCII 0x20..=0x7E and two-byte Latin-1
/// 0xA0..=0xFF (C2 A0..BF without C2 AD, C3 80..BF). Controls, C1 controls and the soft hyphen are never covered.
#[inline]
pub(crate) fn maybe_covered(s: &[u8]) -> bool {
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        if b < 0x80 {
            if !(0x20..0x7F).contains(&b) {
                return false;
            }
            i += 1;
        } else {
            match (b, s.get(i + 1)) {
                (0xC2, Some(&c)) if c >= 0xA0 && c != 0xAD => {}
                (0xC3, Some(_)) => {}
                _ => return false,
            }
            i += 2;
        }
    }
    true
}

/// Whether `s` (after an optional single leading `U+200E`) is non-empty and covered Latin-1.
#[inline]
pub(crate) fn maybe_covered_or_lrm(s: &[u8]) -> bool {
    let (_, rest) = crate::analysis::strip_leading_lrm(s);
    !rest.is_empty() && maybe_covered(rest)
}

/// Whether a text can be in the table's covered set at all (ASCII and two-byte Latin-1, lead bytes C2/C3): a
/// cheap filter so fonts that only ever shape other scripts never build a table.
#[inline]
fn latin1_only(s: &[u8]) -> bool {
    s.iter().all(|&b| b < 0xC4)
}

impl FastShaper {
    fn entry(&mut self, blob: u64, index: u32, data: &[u8], vars: &[harfrust::Variation]) -> usize {
        let same = |e: &Entry| {
            e.blob == blob
                && e.index == index
                && e.vars.len() == vars.len()
                && e.vars.iter().zip(vars).all(|(a, b)| a.0 == b.tag.to_be_bytes() && a.1.to_bits() == b.value.to_bits())
        };
        if let Some(i) = self.tables.iter().position(same) {
            return i;
        }
        let uvars: Vec<([u8; 4], f32)> = vars.iter().map(|v| (v.tag.to_be_bytes(), v.value)).collect();
        let shaper = cached_shaper(data, index, &uvars);
        let coords = harfrust::FontRef::from_index(data, index)
            .map(|f| harfrust::ShaperInstance::from_variations(&f, vars.iter().copied()).coords().to_vec())
            .unwrap_or_default();
        self.tables.push(Entry { blob, index, vars: uvars, shaper, coords });
        self.tables.len() - 1
    }

    fn size_meta(
        &mut self,
        i: usize,
        data: &[u8],
        index: u32,
        vars: &[harfrust::Variation],
        size: f32,
    ) -> (i32, Option<(u16, i32)>) {
        let bits = size.to_bits();
        if let Some(t) = self.tracks.iter().find(|t| t.0 == i && t.1 == bits) {
            return (t.2, t.3);
        }
        let sh = self.tables[i].shaper.as_deref().unwrap();
        let (trk, lrm) = track_and_lrm(data, index, vars, size, sh);
        self.tracks.push((i, bits, trk, lrm));
        (trk, lrm)
    }

    /// Whether this font instance has a table covering every character of `text` (`maybe_covered_or_lrm` text).
    pub(crate) fn covers(&mut self, blob: u64, index: u32, data: &[u8], vars: &[harfrust::Variation], text: &str) -> bool {
        let (has_lrm, s) = crate::analysis::strip_leading_lrm(text.as_bytes());
        if s.is_empty() {
            return false;
        }
        let i = self.entry(blob, index, data, vars);
        let Some(sh) = self.tables[i].shaper.as_deref() else { return false };
        if has_lrm && !sh.script.lrm_inert {
            return false;
        }
        let cov = &sh.script.covered;
        let mut k = 0;
        while k < s.len() {
            let (cp, n) = match s[k] {
                b if b < 0x80 => (b, 1),
                0xC2 => (s[k + 1], 2),
                _ => (s[k + 1] + 0x40, 2),
            };
            if !cov.contains(cp) {
                return false;
            }
            k += n;
        }
        true
    }

    /// `covers` over already decoded Latin-1 codepoints (graft 6's single decode pass), with optional leading `U+200E`.
    pub(crate) fn covers_cps_with_lrm(
        &mut self,
        has_lrm: bool,
        blob: u64,
        index: u32,
        data: &[u8],
        vars: &[harfrust::Variation],
        cps: &[u8],
    ) -> bool {
        let i = self.entry(blob, index, data, vars);
        let Some(sh) = self.tables[i].shaper.as_deref() else { return false };
        if has_lrm && !sh.script.lrm_inert {
            return false;
        }
        let w = sh.script.covered.0;
        // Branch-free: OR together "not covered" over every codepoint.
        let mut miss = 0u64;
        for &cp in cps {
            miss |= !(w[(cp >> 6) as usize] >> (cp & 63)) & 1;
        }
        miss == 0
    }

    /// Shapes `text` with the table of this font instance. `false` sends the segment to harfrust.
    pub(crate) fn shape(&mut self, blob: u64, index: u32, data: &[u8], vars: &[harfrust::Variation], text: &str, size: f32) -> bool {
        let (has_lrm, rest_bytes) = crate::analysis::strip_leading_lrm(text.as_bytes());
        if rest_bytes.is_empty() || !latin1_only(rest_bytes) {
            return false;
        }
        let i = self.entry(blob, index, data, vars);
        let Some(sh) = self.tables[i].shaper.as_deref() else { return false };
        if has_lrm && !sh.script.lrm_inert {
            return false;
        }
        let rest_str = if has_lrm { &text[3..] } else { text };
        if !sh.shape_into(rest_str, size, &mut self.run) {
            return false;
        }
        let (trk, lrm) = self.size_meta(i, data, index, vars, size);
        if has_lrm && lrm.is_none() {
            return false;
        }
        self.last = i;
        self.track = trk;
        self.leading_lrm = if has_lrm { lrm } else { None };
        true
    }

    /// Graft 5: shapes segment `k` of a simple build into its own slot (`false`: the table refuses it).
    pub(crate) fn shape_seg(&mut self, k: usize, blob: u64, index: u32, data: &[u8], vars: &[harfrust::Variation], text: &str, size: f32) -> bool {
        if !self.shape(blob, index, data, vars, text, size) {
            return false;
        }
        if self.segs.len() <= k {
            self.segs.resize_with(k + 1, Default::default);
        }
        let seg = &mut self.segs[k];
        core::mem::swap(&mut seg.0, &mut self.run);
        seg.1 = self.last;
        seg.2 = self.track;
        seg.3 = self.leading_lrm;
        true
    }

    /// Segment `k` of a simple build: its slots and its instance's normalized coordinates.
    pub(crate) fn seg(&self, k: usize) -> (crate::layout::data::SlotRun<'_>, &[harfrust::NormalizedCoord]) {
        let (r, e, track, leading_lrm) = &self.segs[k];
        (
            crate::layout::data::SlotRun {
                gid: &r.gid,
                x: &r.x,
                cluster: (!r.identity_clusters).then_some(&r.cluster[..]),
                width: r.width,
                track: *track,
                leading_lrm: *leading_lrm,
            },
            &self.tables[*e].coords,
        )
    }

    /// The normalized coordinates of the last shaped segment's instance.
    pub(crate) fn coords(&self) -> &[harfrust::NormalizedCoord] {
        &self.tables[self.last].coords
    }

    /// The last shaped segment as harfrust's glyph stream: font units, zero offsets (an offset is a trigger),
    /// `cluster` = the char index of the glyph's first character in `text` (parley adds chars with their index).
    pub(crate) fn glyphs<'a>(&'a self, text: &'a str) -> impl Iterator<Item = ShapedGlyph> + 'a {
        let r = &self.run;
        let lrm = self.leading_lrm;
        let rest_bytes = if lrm.is_some() { &text.as_bytes()[3..] } else { text.as_bytes() };
        let ch_bias = u32::from(lrm.is_some());
        let first = lrm.into_iter().map(|(gid, adv)| ShapedGlyph {
            id: gid as u32,
            cluster: 0,
            x_advance: adv,
            x_offset: 0,
            y_offset: 0,
        });
        let (mut byte, mut ch) = (0usize, 0u32);
        let rest = (0..r.len()).map(move |k| {
            let c = r.cluster_of(k) as usize;
            // Count the chars between the previous glyph's cluster and this one (non-continuation bytes).
            while byte < c {
                ch += (rest_bytes[byte] & 0xC0 != 0x80) as u32;
                byte += 1;
            }
            let next = if k + 1 < r.len() { r.x[k + 1] } else { r.width };
            ShapedGlyph {
                id: r.gid[k] as u32,
                cluster: ch + ch_bias,
                x_advance: next - r.x[k] + self.track,
                x_offset: 0,
                y_offset: 0,
            }
        });
        first.chain(rest)
    }
}

/// Computes `(aat_track, leading_lrm_glyph)` directly from harfrust at `size`.
/// `aat_track` is 0 unless the face carries `trak` + `STAT`. `leading_lrm_glyph` is `Some((gid, x_advance))` when
/// `sh.script.lrm_inert` holds and harfrust shapes `"\u{200e} "` into a standalone zero-offset cluster-0 glyph
/// followed by the space glyph.
fn track_and_lrm(
    data: &[u8],
    index: u32,
    vars: &[harfrust::Variation],
    size: f32,
    sh: &Shaper,
) -> (i32, Option<(u16, i32)>) {
    use harfrust::{Direction, ShapeOptions, ShapePlan, ShaperData, ShaperInstance, UnicodeBuffer};
    use skrifa::raw::TableProvider as _;
    let Ok(f) = harfrust::FontRef::from_index(data, index) else { return (0, None) };
    let has_trak = f.trak().is_ok() && f.stat().is_ok();
    if !has_trak && sh.script.lrm_inert && sh.script.covered.contains(b' ') {
        return (0, Some((sh.script.gid[b' ' as usize], 0)));
    }
    let data_ = ShaperData::new(&f);
    let inst = ShaperInstance::from_variations(&f, vars.iter().copied());
    let hs = data_.shaper(&f).instance(Some(&inst)).build();
    let latin = harfrust::Script::from_iso15924_tag(harfrust::Tag::new(b"Latn")).unwrap();
    let plan = ShapePlan::new(&hs, Direction::LeftToRight, Some(latin), None, &[]);
    let trk = if has_trak {
        let mut b = UnicodeBuffer::new();
        b.add(' ', 0);
        b.set_direction(Direction::LeftToRight);
        b.set_script(latin);
        let g = hs.shape(b, ShapeOptions::new().plan(Some(&plan)).point_size(Some(size)));
        let mut run = GlyphRun::default();
        if sh.shape_into(" ", size, &mut run) {
            g.glyph_positions()[0].x_advance - run.width
        } else {
            0
        }
    } else {
        0
    };
    let lrm = if sh.script.lrm_inert {
        let mut b = UnicodeBuffer::new();
        b.add('\u{200e}', 0);
        b.add(' ', 1);
        b.set_direction(Direction::LeftToRight);
        b.set_script(latin);
        let g = hs.shape(b, ShapeOptions::new().plan(Some(&plan)).point_size(Some(size)));
        let infos = g.glyph_infos();
        let pos = g.glyph_positions();
        if infos.len() == 2
            && infos[0].cluster == 0
            && infos[1].cluster == 1
            && pos[0].x_offset == 0
            && pos[0].y_offset == 0
        {
            u16::try_from(infos[0].glyph_id)
                .ok()
                .map(|gid| (gid, pos[0].x_advance))
        } else {
            None
        }
    } else {
        None
    };
    (trk, lrm)
}
