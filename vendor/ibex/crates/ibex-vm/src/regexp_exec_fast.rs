//! Fast-path prefilters, scan-run loops, and entry points for `CompiledRegExp` (split from `regexp_exec.rs`).

use crate::regexp::{
    CaptureSlots, CompiledRegExp, FLAG_I, FLAG_U, FLAG_Y, MAX_BACKTRACK_STEPS, Op, RegExpError,
    RegExpInput, RegExpMatch, is_digit, is_line_term, is_space, is_word, units_eq,
};
use crate::regexp_exec::{ExecScratch, FlatMatches, UNSET, charge_steps};

#[inline(always)]
pub(crate) fn read_u16_le(bytes: &[u8], unit_idx: usize) -> u16 {
    let off = unit_idx * 2;
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

#[inline]
pub(crate) fn find_line_term_latin1(bytes: &[u8], start: usize) -> Option<usize> {
    crate::simd::find_byte2_simd(&bytes[start..], b'\n', b'\r').map(|rel| start + rel)
}

#[inline]
pub(crate) fn find_line_term_utf16(bytes: &[u8], start_unit: usize, len_units: usize) -> Option<usize> {
    crate::simd::find_u16_line_term_le_bytes_simd(&bytes[start_unit * 2..len_units * 2])
        .map(|rel| start_unit + rel)
}

#[inline]
fn find_ascii_unit_utf16(bytes: &[u8], start_unit: usize, len_units: usize, needle: u8) -> Option<usize> {
    crate::simd::find_u16_le_bytes_simd(&bytes[start_unit * 2..len_units * 2], needle as u16)
        .map(|rel| start_unit + rel)
}

#[inline]
pub(crate) fn utf16_matches_ascii(bytes: &[u8], unit_pos: usize, ascii: &[u8]) -> bool {
    for (k, &b) in ascii.iter().enumerate() {
        if read_u16_le(bytes, unit_pos + k) != b as u16 {
            return false;
        }
    }
    true
}

impl CompiledRegExp {
    /// Execute this RegExp starting at code-unit offset `start_index` with the default step cap.
    /// When `sticky` (`/y` flag) is true, matches ONLY at `start_index`.
    pub fn exec_at(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
    ) -> Result<Option<RegExpMatch>, RegExpError> {
        self.exec_at_budgeted(input, start_index, MAX_BACKTRACK_STEPS).0
    }

    /// Fast path for trivial 1-atom non-Unicode regexes (`/\w/`, `/\s/`, `/\d/`, `/[^...]/`),
    /// strictly bounded by `steps_left` (1 step per 16 scanned code units, min 1).
    #[inline]
    fn try_fast_single_atom(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
        steps_left: &mut usize,
    ) -> Result<Option<Option<(usize, usize)>>, RegExpError> {
        if self.ops.len() != 4 || self.num_captures != 1 {
            return Ok(None);
        }
        if (self.flags & FLAG_U) != 0
            && (!matches!(input, RegExpInput::Latin1(_)) || (self.flags & FLAG_I) != 0)
        {
            return Ok(None);
        }
        if !matches!(
            (&self.ops[0], &self.ops[2], &self.ops[3]),
            (Op::Save(0), Op::Save(1), Op::Match)
        ) || !matches!(
            &self.ops[1],
            Op::Word(_) | Op::Space(_) | Op::Digit(_) | Op::Class(_) | Op::Lit(_)
        ) {
            return Ok(None);
        }
        if *steps_left == 0 {
            return Err(RegExpError::BudgetExceeded);
        }
        let len = input.len();
        if start_index >= len {
            *steps_left -= 1;
            return Ok(Some(None));
        }
        let sticky = (self.flags & FLAG_Y) != 0;
        let icase = (self.flags & FLAG_I) != 0;
        let unicode = (self.flags & FLAG_U) != 0;
        let end_scan = if sticky { start_index + 1 } else { len };
        let scan_limit = end_scan.min(start_index.saturating_add((*steps_left).saturating_mul(16)));
        fn scan_single_atom(
            input: RegExpInput<'_>,
            start: usize,
            limit: usize,
            mut pred: impl FnMut(u16) -> bool,
        ) -> Option<usize> {
            match input {
                RegExpInput::Latin1(b) => {
                    for (i, &ch) in b[start..limit].iter().enumerate() {
                        if pred(ch as u16) {
                            return Some(start + i);
                        }
                    }
                }
                RegExpInput::Utf16(b) => {
                    for p in start..limit {
                        if pred(read_u16_le(b, p)) {
                            return Some(p);
                        }
                    }
                }
            }
            None
        }
        let found = match &self.ops[1] {
            Op::Word(neg) => scan_single_atom(input, start_index, scan_limit, |u| is_word(u) != *neg),
            Op::Space(neg) => scan_single_atom(input, start_index, scan_limit, |u| is_space(u) != *neg),
            Op::Digit(neg) => scan_single_atom(input, start_index, scan_limit, |u| is_digit(u) != *neg),
            Op::Class(cid) => {
                let cls = &self.classes[*cid as usize];
                scan_single_atom(input, start_index, scan_limit, |u| cls.matches(u, icase))
            }
            Op::Lit(lit) => {
                scan_single_atom(input, start_index, scan_limit, |u| units_eq(u, *lit, icase, unicode))
            }
            _ => unreachable!(),
        };
        if let Some(p) = found {
            let scanned = (p - start_index) + 1;
            charge_steps(steps_left, (scanned / 16).max(1))?;
            return Ok(Some(Some((p, p + 1))));
        }
        let scanned = scan_limit - start_index;
        charge_steps(steps_left, scanned.div_ceil(16).max(1))?;
        if scan_limit < end_scan {
            *steps_left = 0;
            return Err(RegExpError::BudgetExceeded);
        }
        Ok(Some(None))
    }

    #[inline]
    fn try_fast_prefix_budgeted(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
        steps_left: &mut usize,
    ) -> Result<Option<Option<(usize, usize)>>, RegExpError> {
        if *steps_left > 0
            && let Some(fast) = self
                .fast_matcher
                .try_exec(input, start_index, self.flags, steps_left)?
        {
            return Ok(Some(fast));
        }
        if *steps_left > 0
            && let (RegExpInput::Utf16(u16_bytes), Some(req)) = (input, self.required_ascii_byte)
            && !matches!(self.fast_matcher, crate::regexp_fast::FastMatcher::RequiredByte(_))
        {
            let len = u16_bytes.len() / 2;
            if start_index > len {
                charge_steps(steps_left, 1)?;
                return Ok(Some(None));
            }
            let rem_units = len - start_index;
            let max_scan = (*steps_left).saturating_mul(32);
            let search_units = rem_units.min(max_scan);
            let slice = &u16_bytes[start_index * 2..(start_index + search_units) * 2];
            if let Some(off) = crate::simd::find_u16_le_bytes_simd(slice, req as u16) {
                charge_steps(steps_left, ((off + 1) / 32).max(1))?;
            } else if search_units < rem_units {
                *steps_left = 0;
                return Err(RegExpError::BudgetExceeded);
            } else {
                charge_steps(steps_left, (rem_units / 32).max(1))?;
                return Ok(Some(None));
            }
        }
        if let Some(fast) = self.try_fast_single_atom(input, start_index, steps_left)? {
            return Ok(Some(fast));
        }
        if self.has_first_ascii_mask && ((self.flags & FLAG_Y) != 0 || self.anchored_start) {
            if (self.anchored_start && start_index > 0) || start_index >= input.len() {
                return Ok(Some(None));
            }
            let u = input.unit(start_index);
            if u < 128 && !self.first_ascii_allows(u as u8) {
                return Ok(Some(None));
            }
        }
        Ok(None)
    }

    /// Execute this RegExp with an explicit deterministic `step_budget`, returning both the
    /// match result and the exact number of steps consumed (even on early stop or error).
    pub fn exec_at_budgeted(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
        step_budget: usize,
    ) -> (Result<Option<RegExpMatch>, RegExpError>, usize) {
        let mut scratch = ExecScratch::new(self.num_captures * 2, self.num_progress_slots);
        self.exec_at_budgeted_with_scratch(input, start_index, step_budget, &mut scratch)
    }

    pub(crate) fn exec_at_budgeted_with_scratch(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
        step_budget: usize,
        scratch: &mut ExecScratch,
    ) -> (Result<Option<RegExpMatch>, RegExpError>, usize) {
        let mut steps_left = step_budget;
        match self.try_fast_prefix_budgeted(input, start_index, &mut steps_left) {
            Ok(Some(fast)) => {
                let cap1 = self.fast_matcher.is_cap1_whole_match();
                let captures = CaptureSlots::from_single(fast, cap1);
                return (
                    Ok(fast.map(|(start, end)| RegExpMatch { start, end, captures })),
                    step_budget.saturating_sub(steps_left).max(1),
                );
            }
            Err(e) => return (Err(e), step_budget.saturating_sub(steps_left)),
            Ok(None) => {}
        }
        if let Some(r) = crate::regexp_dfa::try_dfa_exec_latin1(self, input, start_index, step_budget) { return r; }
        scratch.prepare(self.num_captures * 2, self.num_progress_slots);
        let res = match self.exec_next_into(input, start_index, scratch, &mut steps_left) {
            Ok(true) => {
                let start = scratch.caps[0];
                let end = scratch.caps[1];
                let captures = CaptureSlots::from_iter_exact((0..self.num_captures).map(|i| {
                    let (s, e) = (scratch.caps[i * 2], scratch.caps[i * 2 + 1]);
                    if s != UNSET && e != UNSET { Some((s, e)) } else { None }
                }));
                Ok(Some(RegExpMatch { start, end, captures }))
            }
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        (res, step_budget.saturating_sub(steps_left))
    }

    /// Zero-allocation test returning `Some(match_end)` on match (for `RegExp.prototype.test`).
    pub(crate) fn test_at_budgeted_with_scratch(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
        step_budget: usize,
        scratch: &mut ExecScratch,
    ) -> (Result<Option<usize>, RegExpError>, usize) {
        let mut steps_left = step_budget;
        match self.try_fast_prefix_budgeted(input, start_index, &mut steps_left) {
            Ok(Some(fast)) => {
                return (
                    Ok(fast.map(|(_, end)| end)),
                    step_budget.saturating_sub(steps_left).max(1),
                );
            }
            Err(e) => return (Err(e), step_budget.saturating_sub(steps_left)),
            Ok(None) => {}
        }
        if let Some(r) = crate::regexp_dfa::try_dfa_test_latin1(self, input, start_index, step_budget) { return r; }
        scratch.prepare(self.num_captures * 2, self.num_progress_slots);
        let res = match self.exec_next_into(input, start_index, scratch, &mut steps_left) {
            Ok(true) => Ok(Some(scratch.caps[1])),
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        (res, step_budget.saturating_sub(steps_left))
    }

    /// Find all matches (or just the first if `!global`) into a flat capture buffer,
    /// reusing a single `ExecScratch` with zero per-match heap allocations!
    pub fn exec_all_flat(
        &self,
        input: RegExpInput<'_>,
        global: bool,
    ) -> Result<FlatMatches, RegExpError> {
        self.exec_all_flat_budgeted(input, global, MAX_BACKTRACK_STEPS).0
    }

    /// Find all matches under a single shared `step_budget` across the entire scan,
    /// returning `(result, steps_spent)` even when matching stops early.
    pub fn exec_all_flat_budgeted(
        &self,
        input: RegExpInput<'_>,
        global: bool,
        step_budget: usize,
    ) -> (Result<FlatMatches, RegExpError>, usize) {
        let mut scratch = ExecScratch::new(self.num_captures * 2, self.num_progress_slots);
        self.exec_all_flat_budgeted_with_scratch(input, global, step_budget, &mut scratch)
    }

    pub(crate) fn exec_all_flat_budgeted_with_scratch(
        &self,
        input: RegExpInput<'_>,
        global: bool,
        step_budget: usize,
        scratch: &mut ExecScratch,
    ) -> (Result<FlatMatches, RegExpError>, usize) {
        let fast_cost = input.len().max(1);
        if step_budget >= fast_cost {
            if let Some(fm) = self.fast_matcher.try_exec_all_latin1(input, global, self.flags, self.num_captures) {
                return (Ok(fm), fast_cost);
            }
            if (self.flags & FLAG_Y) == 0
                && let (RegExpInput::Utf16(u16_bytes), Some(req)) = (input, self.required_ascii_byte)
                && crate::simd::find_u16_le_bytes_simd(u16_bytes, req as u16).is_none()
            {
                return (
                    Ok(FlatMatches {
                        num_captures: self.num_captures,
                        caps: Vec::new(),
                    }),
                    fast_cost,
                );
            }
        }
        if let Some(r) = crate::regexp_dfa::try_dfa_exec_all_latin1(self, input, global, step_budget) { return r; }
        let len = input.len();
        let unicode = (self.flags & FLAG_U) != 0;
        let stride = self.num_captures * 2;
        scratch.prepare(stride, self.num_progress_slots);
        let mut out_caps = Vec::with_capacity(if global { stride * 8 } else { stride });
        let mut pos = 0usize;
        let mut steps_left = step_budget;

        while pos <= len {
            match self.exec_next_into(input, pos, scratch, &mut steps_left) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => return (Err(e), step_budget.saturating_sub(steps_left)),
            }
            let m_start = scratch.caps[0];
            let m_end = scratch.caps[1];
            out_caps.extend_from_slice(&scratch.caps);
            if !global {
                break;
            }
            if m_start == m_end {
                pos = input.advance_index(m_end, unicode);
            } else {
                pos = m_end;
            }
        }
        (
            Ok(FlatMatches {
                num_captures: self.num_captures,
                caps: out_caps,
            }),
            step_budget.saturating_sub(steps_left),
        )
    }

    /// Search for the next match at or after `start_index`, writing captures into `scratch.caps`.
    fn exec_next_into(
        &self,
        input: RegExpInput<'_>,
        start_index: usize,
        scratch: &mut ExecScratch,
        steps_left: &mut usize,
    ) -> Result<bool, RegExpError> {
        if *steps_left == 0 {
            return Err(RegExpError::BudgetExceeded);
        }
        *steps_left -= 1;
        let len = input.len();
        if start_index > len {
            return Ok(false);
        }
        let unicode = (self.flags & FLAG_U) != 0;
        let sticky = (self.flags & FLAG_Y) != 0;
        let max_start = if sticky || self.anchored_start {
            if self.anchored_start && start_index > 0 {
                return Ok(false);
            }
            start_index
        } else {
            len
        };

        let mut pos = start_index;

        // Fast multiline `^` line-start scanner on BOTH Latin-1 and UTF-16 inputs!
        if !sticky && self.multiline_anchored_start {
            let plen = self.literal_prefix.len();
            match input {
                RegExpInput::Latin1(bytes) => {
                    if pos > 0 && bytes[pos - 1] != b'\n' && bytes[pos - 1] != b'\r' {
                        if let Some(lt) = find_line_term_latin1(bytes, pos) {
                            pos = lt + 1;
                        } else {
                            return Ok(false);
                        }
                    }
                    while pos <= len {
                        if *steps_left == 0 {
                            return Err(RegExpError::BudgetExceeded);
                        }
                        *steps_left -= 1;
                        let prefix_ok = plen == 0
                            || (pos + plen <= len && bytes[pos..pos + plen] == self.literal_prefix[..]);
                        if prefix_ok && self.try_at(input, pos, scratch, steps_left)? {
                            return Ok(true);
                        }
                        if pos >= len {
                            break;
                        }
                        if let Some(lt) = find_line_term_latin1(bytes, pos) {
                            pos = lt + 1;
                        } else {
                            break;
                        }
                    }
                    return Ok(false);
                }
                RegExpInput::Utf16(bytes) => {
                    if pos > 0 && !is_line_term(read_u16_le(bytes, pos - 1)) {
                        if let Some(lt) = find_line_term_utf16(bytes, pos, len) {
                            pos = lt + 1;
                        } else {
                            return Ok(false);
                        }
                    }
                    while pos <= len {
                        if *steps_left == 0 {
                            return Err(RegExpError::BudgetExceeded);
                        }
                        *steps_left -= 1;
                        let prefix_ok = plen == 0
                            || (pos + plen <= len && utf16_matches_ascii(bytes, pos, &self.literal_prefix));
                        if prefix_ok && self.try_at(input, pos, scratch, steps_left)? {
                            return Ok(true);
                        }
                        if pos >= len {
                            break;
                        }
                        if let Some(lt) = find_line_term_utf16(bytes, pos, len) {
                            pos = lt + 1;
                        } else {
                            break;
                        }
                    }
                    return Ok(false);
                }
            }
        }

        // Fast literal-prefix scanner on BOTH Latin-1 and UTF-16 inputs!
        if !sticky && !self.anchored_start && !self.literal_prefix.is_empty() {
            let first = self.literal_prefix[0];
            let plen = self.literal_prefix.len();
            match input {
                RegExpInput::Latin1(bytes) => {
                    while pos + plen <= len {
                        if *steps_left == 0 {
                            return Err(RegExpError::BudgetExceeded);
                        }
                        *steps_left -= 1;
                        let Some(rel) = crate::simd::find_byte_simd(&bytes[pos..], first) else {
                            return Ok(false);
                        };
                        pos += rel;
                        if pos + plen > len {
                            return Ok(false);
                        }
                        if (plen == 1 || bytes[pos..pos + plen] == self.literal_prefix[..])
                            && self.try_at(input, pos, scratch, steps_left)?
                        {
                            return Ok(true);
                        }
                        pos += 1;
                    }
                    return Ok(false);
                }
                RegExpInput::Utf16(bytes) => {
                    while pos + plen <= len {
                        if *steps_left == 0 {
                            return Err(RegExpError::BudgetExceeded);
                        }
                        *steps_left -= 1;
                        let Some(hit) = find_ascii_unit_utf16(bytes, pos, len, first) else {
                            return Ok(false);
                        };
                        pos = hit;
                        if pos + plen > len {
                            return Ok(false);
                        }
                        if (plen == 1 || utf16_matches_ascii(bytes, pos, &self.literal_prefix))
                            && self.try_at(input, pos, scratch, steps_left)?
                        {
                            return Ok(true);
                        }
                        pos += 1;
                    }
                    return Ok(false);
                }
            }
        }

        let fbm = if matches!(input, RegExpInput::Latin1(_)) { self.fast_matcher.latin1_first_byte_mask() } else { None };
        while pos <= max_start {
            if let (Some((mask, bail)), RegExpInput::Latin1(bytes)) = (fbm, input) {
                if pos >= len { break; }
                let b = bytes[pos];
                if !if b < 128 { ((mask[(b >> 6) as usize] >> (b & 63)) & 1) != 0 } else { bail } {
                    if pos == max_start { break; }
                    pos += 1; continue;
                }
            } else if self.has_first_ascii_mask {
                if pos >= len {
                    break;
                }
                let u = input.unit(pos);
                if u < 128 && !self.first_ascii_allows(u as u8) {
                    if pos == max_start {
                        break;
                    }
                    pos += 1;
                    continue;
                }
            }
            if self.try_at(input, pos, scratch, steps_left)? {
                return Ok(true);
            }
            if pos == max_start {
                break;
            }
            pos = input.advance_index(pos, unicode);
        }
        Ok(false)
    }

    #[inline]
    fn try_at(
        &self,
        input: RegExpInput<'_>,
        start_sp: usize,
        scratch: &mut ExecScratch,
        steps_left: &mut usize,
    ) -> Result<bool, RegExpError> {
        scratch.reset();
        if self.exec_ops(&self.ops, input, start_sp, false, scratch, steps_left)? {
            if scratch.caps[0] == UNSET {
                scratch.caps[0] = start_sp;
            }
            if scratch.caps[1] == UNSET {
                scratch.caps[1] = start_sp;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[inline]
    pub(crate) fn scan_class_run(&self, cid: u16, input: RegExpInput<'_>, start: usize, icase: bool) -> usize {
        let cc = &self.classes[cid as usize];
        let len = input.len();
        let mut sp = start;
        match input {
            RegExpInput::Latin1(b) if !icase && cc.specials == 0 && cc.unicode_props.is_empty() => {
                let bits = cc.ascii_bits;
                let neg = cc.negated;
                let has_ranges = !cc.ranges.is_empty();
                while sp < len {
                    let ch = b[sp];
                    let mut hit = if ch < 128 {
                        ((bits[(ch >> 6) as usize] >> (ch & 63)) & 1) != 0
                    } else if has_ranges {
                        cc.matches_non_ascii(ch as u16, false)
                    } else {
                        false
                    };
                    if neg {
                        hit = !hit;
                    }
                    if !hit {
                        break;
                    }
                    sp += 1;
                }
            }
            RegExpInput::Utf16(b) if !icase && cc.specials == 0 && cc.unicode_props.is_empty() => {
                let bits = cc.ascii_bits;
                let neg = cc.negated;
                let has_ranges = !cc.ranges.is_empty();
                while sp < len {
                    let u = read_u16_le(b, sp);
                    let mut hit = if u < 128 {
                        let ch = u as u8;
                        ((bits[(ch >> 6) as usize] >> (ch & 63)) & 1) != 0
                    } else if has_ranges {
                        cc.matches_non_ascii(u, false)
                    } else {
                        false
                    };
                    if neg {
                        hit = !hit;
                    }
                    if !hit {
                        break;
                    }
                    sp += 1;
                }
            }
            _ => {
                while sp < len && cc.matches(input.unit(sp), icase) {
                    sp += 1;
                }
            }
        }
        sp
    }

    #[inline]
    pub(crate) fn scan_dot_run(&self, input: RegExpInput<'_>, start: usize, dot_all: bool) -> usize {
        let len = input.len();
        if dot_all {
            return len;
        }
        match input {
            RegExpInput::Latin1(b) => find_line_term_latin1(b, start).unwrap_or(len),
            RegExpInput::Utf16(b) => find_line_term_utf16(b, start, len).unwrap_or(len),
        }
    }

    /// Unicode-aware code-point scan returning `(end_sp, cp_count, min_sp)`.
    #[inline]
    pub(crate) fn scan_unicode_run<F: Fn(u32) -> bool>(
        input: RegExpInput<'_>,
        start: usize,
        min: usize,
        pred: F,
    ) -> (usize, usize, usize) {
        let len = input.len();
        let mut sp = start;
        let mut count = 0usize;
        let mut min_sp = start;
        while sp < len {
            let (cp, w) = input.decode_forward(sp, true);
            if !pred(cp) {
                break;
            }
            sp += w;
            count += 1;
            if count == min {
                min_sp = sp;
            }
        }
        (sp, count, min_sp)
    }

}
