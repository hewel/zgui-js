//! Execution engine for pure-Rust UTF-16 / Latin-1 ES2024 `RegExp` VM.
//!
//! Separated from `regexp.rs` to keep source files well within caps while adding:
//! - Fast multiline `^` line-start and literal-prefix prefilters for BOTH Latin-1 and UTF-16.
//! - Zero-backtrack `PossessiveClass` / `PossessiveDot` opcodes.
//! - Zero-per-match-allocation `exec_all_flat` global matcher reusing a single `ExecScratch`.
//!
//! @ref LLP 0003#2-pure-rust-regexp-engine-cratesibex-vmsrcregexprs — RegExp execution engine

use crate::regexp::{
    CompiledRegExp, FLAG_I, FLAG_M, FLAG_S, FLAG_U, MAX_BT_STACK, Op, RegExpError, RegExpInput,
    is_digit, is_digit_cp, is_line_term, is_line_term_cp, is_space, is_space_cp, is_word,
    is_word_cp, units_eq,
};
use crate::regexp_exec_fast::utf16_matches_ascii;

pub(crate) const UNSET: usize = usize::MAX;

/// Flat zero-allocation match table produced by `CompiledRegExp::exec_all_flat`.
/// Each match occupies `stride = num_captures * 2` entries in `caps`:
/// `caps[m * stride + g * 2]` = start (or `UNSET`), `caps[m * stride + g * 2 + 1]` = end (or `UNSET`).
pub struct FlatMatches {
    pub num_captures: usize,
    pub caps: Vec<usize>,
}

impl FlatMatches {
    #[inline(always)]
    pub fn len(&self) -> usize {
        if self.num_captures == 0 {
            0
        } else {
            self.caps.len() / (self.num_captures * 2)
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.caps.is_empty()
    }

    #[inline(always)]
    pub fn match_span(&self, match_idx: usize) -> (usize, usize) {
        let base = match_idx * self.num_captures * 2;
        (self.caps[base], self.caps[base + 1])
    }

    #[inline(always)]
    pub fn capture(&self, match_idx: usize, group: usize) -> Option<(usize, usize)> {
        if group >= self.num_captures {
            return None;
        }
        let base = match_idx * self.num_captures * 2 + group * 2;
        let s = self.caps[base];
        let e = self.caps[base + 1];
        if s != UNSET && e != UNSET {
            Some((s, e))
        } else {
            None
        }
    }
}

#[derive(Copy, Clone)]
enum BtEntry {
    Branch {
        pc: usize,
        sp: usize,
        caps_off: usize,
        prog_off: usize,
    },
    Range {
        pc: usize,
        sp_cur: usize,
        sp_min: usize,
        caps_off: usize,
        prog_off: usize,
    },
}

#[derive(Default)]
pub(crate) struct ExecScratch {
    pub(crate) caps: Vec<usize>,
    pub(crate) prog: Vec<usize>,
    bt: Vec<BtEntry>,
    bt_caps: Vec<usize>,
    bt_prog: Vec<usize>,
    sub_pool: Option<Box<ExecScratch>>,
}

impl ExecScratch {
    pub(crate) fn new(num_cap_slots: usize, num_prog_slots: usize) -> Self {
        Self {
            caps: vec![UNSET; num_cap_slots],
            prog: vec![UNSET; num_prog_slots],
            bt: Vec::with_capacity(32),
            bt_caps: Vec::with_capacity(num_cap_slots * 8),
            bt_prog: Vec::with_capacity(num_prog_slots * 8),
            sub_pool: None,
        }
    }

    #[inline]
    pub(crate) fn reset_for_reuse(&mut self) {
        self.caps.clear();
        self.prog.clear();
        self.bt.clear();
        self.bt_caps.clear();
        self.bt_prog.clear();
        self.sub_pool = None;
        if self.bt.capacity() > 4096 {
            self.bt.shrink_to(256);
        }
        if self.bt_caps.capacity() > 4096 {
            self.bt_caps.shrink_to(256);
        }
        if self.bt_prog.capacity() > 4096 {
            self.bt_prog.shrink_to(256);
        }
    }

    #[inline(always)]
    pub(crate) fn prepare(&mut self, num_cap_slots: usize, num_prog_slots: usize) {
        self.caps.clear();
        self.caps.resize(num_cap_slots, UNSET);
        self.prog.clear();
        self.prog.resize(num_prog_slots, UNSET);
        self.bt.clear();
        self.bt_caps.clear();
        self.bt_prog.clear();
    }

    #[inline(always)]
    pub(crate) fn reset(&mut self) {
        self.caps.fill(UNSET);
        if !self.prog.is_empty() {
            self.prog.fill(UNSET);
        }
        self.bt.clear();
        self.bt_caps.clear();
        self.bt_prog.clear();
    }
}


impl CompiledRegExp {
    pub(crate) fn exec_ops(
        &self,
        ops: &[Op],
        input: RegExpInput<'_>,
        start_sp: usize,
        reverse: bool,
        scratch: &mut ExecScratch,
        steps_left: &mut usize,
    ) -> Result<bool, RegExpError> {
        let len = input.len();
        let icase = (self.flags & FLAG_I) != 0;
        let multiline = (self.flags & FLAG_M) != 0;
        let dot_all = (self.flags & FLAG_S) != 0;
        let unicode = (self.flags & FLAG_U) != 0;
        let unicode_utf16 = unicode && matches!(input, RegExpInput::Utf16(_));

        let mut pc = 0usize;
        let mut sp = start_sp;
        let cap_len = scratch.caps.len();
        let prog_len = scratch.prog.len();

        loop {
            if *steps_left == 0 {
                return Err(RegExpError::BudgetExceeded);
            }
            *steps_left -= 1;

            let matched = match &ops[pc] {
                Op::Match => return Ok(true),
                Op::Lit(u) => {
                    if !reverse {
                        if sp < len && units_eq(input.unit(sp), *u, icase, unicode) {
                            sp += 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if sp > 0 && units_eq(input.unit(sp - 1), *u, icase, unicode) {
                        sp -= 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Op::LitBytes(lit) => {
                    let n = lit.len();
                    if sp + n <= len {
                        let ok = match input {
                            RegExpInput::Latin1(b) => &b[sp..sp + n] == lit.as_slice(),
                            RegExpInput::Utf16(b) => utf16_matches_ascii(b, sp, lit),
                        };
                        if ok {
                            sp += n;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                Op::Dot => {
                    if !unicode_utf16 {
                        if !reverse {
                            if sp < len && (dot_all || !is_line_term(input.unit(sp))) {
                                sp += 1;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else if sp > 0 && (dot_all || !is_line_term(input.unit(sp - 1))) {
                            sp -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if !reverse {
                        if sp < len {
                            let (cp, w) = input.decode_forward(sp, true);
                            if dot_all || !is_line_term_cp(cp) {
                                sp += w;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else if sp > 0 {
                        let (cp, w) = input.decode_backward(sp, true);
                        if dot_all || !is_line_term_cp(cp) {
                            sp -= w;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                Op::Class(cid) => {
                    let cc = &self.classes[*cid as usize];
                    if !unicode_utf16 {
                        if !reverse {
                            if sp < len && cc.matches(input.unit(sp), icase) {
                                sp += 1;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else if sp > 0 && cc.matches(input.unit(sp - 1), icase) {
                            sp -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if !reverse {
                        if sp < len {
                            let (cp, w) = input.decode_forward(sp, true);
                            if cc.matches_cp(cp, icase) {
                                sp += w;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else if sp > 0 {
                        let (cp, w) = input.decode_backward(sp, true);
                        if cc.matches_cp(cp, icase) {
                            sp -= w;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                Op::PossessiveClass(cid, min) => {
                    let start = sp;
                    let count = if !unicode_utf16 {
                        sp = self.scan_class_run(*cid, input, start, icase);
                        sp - start
                    } else {
                        let cc = &self.classes[*cid as usize];
                        let (end_sp, cnt, _) =
                            Self::scan_unicode_run(input, start, *min, |cp| cc.matches_cp(cp, icase));
                        sp = end_sp;
                        cnt
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        pc += 1;
                        true
                    }
                }
                Op::PossessiveDot(min) => {
                    let start = sp;
                    let count = if !unicode_utf16 {
                        sp = self.scan_dot_run(input, start, dot_all);
                        sp - start
                    } else {
                        let (end_sp, cnt, _) = Self::scan_unicode_run(input, start, *min, |cp| {
                            dot_all || !is_line_term_cp(cp)
                        });
                        sp = end_sp;
                        cnt
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        pc += 1;
                        true
                    }
                }
                Op::GreedyClass(cid, min) => {
                    let start = sp;
                    let (count, min_sp) = if !unicode_utf16 {
                        sp = self.scan_class_run(*cid, input, start, icase);
                        (sp - start, start + *min)
                    } else {
                        let cc = &self.classes[*cid as usize];
                        let (end_sp, cnt, msp) =
                            Self::scan_unicode_run(input, start, *min, |cp| cc.matches_cp(cp, icase));
                        sp = end_sp;
                        (cnt, msp)
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        if count > *min {
                            let prev = if unicode_utf16 {
                                sp - input.decode_backward(sp, true).1
                            } else {
                                sp - 1
                            };
                            push_range(scratch, pc + 1, prev, min_sp)?;
                        }
                        pc += 1;
                        true
                    }
                }
                Op::GreedyDot(min) => {
                    let start = sp;
                    let (count, min_sp) = if !unicode_utf16 {
                        sp = self.scan_dot_run(input, start, dot_all);
                        (sp - start, start + *min)
                    } else {
                        let (end_sp, cnt, msp) = Self::scan_unicode_run(input, start, *min, |cp| {
                            dot_all || !is_line_term_cp(cp)
                        });
                        sp = end_sp;
                        (cnt, msp)
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        if count > *min {
                            let prev = if unicode_utf16 {
                                sp - input.decode_backward(sp, true).1
                            } else {
                                sp - 1
                            };
                            push_range(scratch, pc + 1, prev, min_sp)?;
                        }
                        pc += 1;
                        true
                    }
                }
                Op::GreedyDigit(neg, min) => {
                    let start = sp;
                    let (count, min_sp) = if !unicode_utf16 {
                        while sp < len && (is_digit(input.unit(sp)) != *neg) {
                            sp += 1;
                        }
                        (sp - start, start + *min)
                    } else {
                        let (end_sp, cnt, msp) = Self::scan_unicode_run(input, start, *min, |cp| {
                            is_digit_cp(cp) != *neg
                        });
                        sp = end_sp;
                        (cnt, msp)
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        if count > *min {
                            let prev = if unicode_utf16 {
                                sp - input.decode_backward(sp, true).1
                            } else {
                                sp - 1
                            };
                            push_range(scratch, pc + 1, prev, min_sp)?;
                        }
                        pc += 1;
                        true
                    }
                }
                Op::GreedyWord(neg, min) => {
                    let start = sp;
                    let (count, min_sp) = if !unicode_utf16 {
                        while sp < len && (is_word(input.unit(sp)) != *neg) {
                            sp += 1;
                        }
                        (sp - start, start + *min)
                    } else {
                        let (end_sp, cnt, msp) = Self::scan_unicode_run(input, start, *min, |cp| {
                            is_word_cp(cp) != *neg
                        });
                        sp = end_sp;
                        (cnt, msp)
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        if count > *min {
                            let prev = if unicode_utf16 {
                                sp - input.decode_backward(sp, true).1
                            } else {
                                sp - 1
                            };
                            push_range(scratch, pc + 1, prev, min_sp)?;
                        }
                        pc += 1;
                        true
                    }
                }
                Op::GreedySpace(neg, min) => {
                    let start = sp;
                    let (count, min_sp) = if !unicode_utf16 {
                        while sp < len && (is_space(input.unit(sp)) != *neg) {
                            sp += 1;
                        }
                        (sp - start, start + *min)
                    } else {
                        let (end_sp, cnt, msp) = Self::scan_unicode_run(input, start, *min, |cp| {
                            is_space_cp(cp) != *neg
                        });
                        sp = end_sp;
                        (cnt, msp)
                    };
                    charge_steps(steps_left, count)?;
                    if count < *min {
                        false
                    } else {
                        if count > *min {
                            let prev = if unicode_utf16 {
                                sp - input.decode_backward(sp, true).1
                            } else {
                                sp - 1
                            };
                            push_range(scratch, pc + 1, prev, min_sp)?;
                        }
                        pc += 1;
                        true
                    }
                }
                Op::Digit(neg) => {
                    if !unicode_utf16 {
                        if !reverse {
                            if sp < len && (is_digit(input.unit(sp)) != *neg) {
                                sp += 1;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else if sp > 0 && (is_digit(input.unit(sp - 1)) != *neg) {
                            sp -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if !reverse {
                        if sp < len {
                            let (cp, w) = input.decode_forward(sp, true);
                            if is_digit_cp(cp) != *neg {
                                sp += w;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else if sp > 0 {
                        let (cp, w) = input.decode_backward(sp, true);
                        if is_digit_cp(cp) != *neg {
                            sp -= w;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                Op::Word(neg) => {
                    if !unicode_utf16 {
                        if !reverse {
                            if sp < len && (is_word(input.unit(sp)) != *neg) {
                                sp += 1;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else if sp > 0 && (is_word(input.unit(sp - 1)) != *neg) {
                            sp -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if !reverse {
                        if sp < len {
                            let (cp, w) = input.decode_forward(sp, true);
                            if is_word_cp(cp) != *neg {
                                sp += w;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else if sp > 0 {
                        let (cp, w) = input.decode_backward(sp, true);
                        if is_word_cp(cp) != *neg {
                            sp -= w;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                Op::Space(neg) => {
                    if !unicode_utf16 {
                        if !reverse {
                            if sp < len && (is_space(input.unit(sp)) != *neg) {
                                sp += 1;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else if sp > 0 && (is_space(input.unit(sp - 1)) != *neg) {
                            sp -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if !reverse {
                        if sp < len {
                            let (cp, w) = input.decode_forward(sp, true);
                            if is_space_cp(cp) != *neg {
                                sp += w;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else if sp > 0 {
                        let (cp, w) = input.decode_backward(sp, true);
                        if is_space_cp(cp) != *neg {
                            sp -= w;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                Op::AnchorStart => {
                    let ok = sp == 0 || (multiline && is_line_term(input.unit(sp - 1)));
                    if ok {
                        pc += 1;
                    }
                    ok
                }
                Op::AnchorEnd => {
                    let ok = sp == len || (multiline && is_line_term(input.unit(sp)));
                    if ok {
                        pc += 1;
                    }
                    ok
                }
                Op::WordBoundary(neg) => {
                    let left_w = sp > 0 && is_word(input.unit(sp - 1));
                    let right_w = sp < len && is_word(input.unit(sp));
                    let ok = (left_w != right_w) != *neg;
                    if ok {
                        pc += 1;
                    }
                    ok
                }
                Op::Backref(idx) => {
                    let gi = *idx as usize;
                    if gi >= self.num_captures {
                        pc += 1;
                        true
                    } else {
                        let s = scratch.caps[gi * 2];
                        let e = scratch.caps[gi * 2 + 1];
                        if s == UNSET || e == UNSET {
                            pc += 1;
                            true
                        } else {
                            let clen = e - s;
                            charge_steps(steps_left, clen)?;
                            if !reverse {
                                if sp + clen <= len
                                    && (0..clen).all(|k| {
                                        units_eq(input.unit(sp + k), input.unit(s + k), icase, unicode)
                                    })
                                {
                                    sp += clen;
                                    pc += 1;
                                    true
                                } else {
                                    false
                                }
                            } else if sp >= clen
                                && (0..clen).all(|k| {
                                    units_eq(input.unit(sp - clen + k), input.unit(s + k), icase, unicode)
                                })
                            {
                                sp -= clen;
                                pc += 1;
                                true
                            } else {
                                false
                            }
                        }
                    }
                }
                Op::Save(slot) => {
                    scratch.caps[*slot as usize] = sp;
                    pc += 1;
                    true
                }
                Op::ClearCaptures(lo, hi) => {
                    for g in (*lo as usize)..=(*hi as usize) {
                        scratch.caps[g * 2] = UNSET;
                        scratch.caps[g * 2 + 1] = UNSET;
                    }
                    pc += 1;
                    true
                }
                Op::Jump(target) => {
                    pc = *target;
                    true
                }
                Op::Split(first, second) => {
                    if scratch.bt.len() >= MAX_BT_STACK {
                        return Err(RegExpError::StackOverflow);
                    }
                    let caps_off = scratch.bt_caps.len();
                    let prog_off = scratch.bt_prog.len();
                    scratch.bt_caps.extend_from_slice(&scratch.caps);
                    scratch.bt_prog.extend_from_slice(&scratch.prog);
                    scratch.bt.push(BtEntry::Branch {
                        pc: *second,
                        sp,
                        caps_off,
                        prog_off,
                    });
                    pc = *first;
                    true
                }
                Op::MarkProgress(slot) => {
                    scratch.prog[*slot as usize] = sp;
                    pc += 1;
                    true
                }
                Op::CheckProgress(slot) => {
                    if scratch.prog[*slot as usize] == sp {
                        false
                    } else {
                        pc += 1;
                        true
                    }
                }
                Op::SetCounter(slot, val) => {
                    scratch.prog[*slot as usize] = *val;
                    pc += 1;
                    true
                }
                Op::DecCounter(slot) => {
                    scratch.prog[*slot as usize] -= 1;
                    pc += 1;
                    true
                }
                Op::DecAndJnz(slot, target) => {
                    let v = scratch.prog[*slot as usize] - 1;
                    scratch.prog[*slot as usize] = v;
                    pc = if v > 0 { *target } else { pc + 1 };
                    true
                }
                Op::JZero(slot, target) => {
                    pc = if scratch.prog[*slot as usize] == 0 { *target } else { pc + 1 };
                    true
                }
                Op::Lookaround(sub_id, positive, behind) => {
                    let sub = &self.sub_progs[*sub_id as usize];
                    if !*behind && !unicode_utf16 && sub.ops.len() == 2 && matches!(sub.ops[1], Op::Match) {
                        let quick = match sub.ops[0] {
                            Op::Lit(u) => Some(sp < len && units_eq(input.unit(sp), u, icase, unicode)),
                            Op::Class(cid) => Some(sp < len && self.classes[cid as usize].matches(input.unit(sp), icase)),
                            _ => None,
                        };
                        if let Some(hit) = quick {
                            if *steps_left == 0 { return Err(RegExpError::BudgetExceeded); }
                            *steps_left -= 1;
                            if hit == *positive { pc += 1; true } else { false }
                        } else {
                            let mut sub_s = scratch.sub_pool.take().unwrap_or_default();
                            sub_s.prepare(cap_len, prog_len);
                            sub_s.caps.copy_from_slice(&scratch.caps);
                            let res = self.exec_ops(&sub.ops, input, sp, false, &mut sub_s, steps_left);
                            let hit = match res {
                                Ok(h) => { if h && *positive { scratch.caps.copy_from_slice(&sub_s.caps); } scratch.sub_pool = Some(sub_s); h }
                                Err(e) => { scratch.sub_pool = Some(sub_s); return Err(e); }
                            };
                            if hit == *positive { pc += 1; true } else { false }
                        }
                    } else {
                        let mut sub_s = scratch.sub_pool.take().unwrap_or_default();
                        sub_s.prepare(cap_len, prog_len);
                        sub_s.caps.copy_from_slice(&scratch.caps);
                        let res = self.exec_ops(&sub.ops, input, sp, *behind, &mut sub_s, steps_left);
                        let hit = match res {
                            Ok(h) => { if h && *positive { scratch.caps.copy_from_slice(&sub_s.caps); } scratch.sub_pool = Some(sub_s); h }
                            Err(e) => { scratch.sub_pool = Some(sub_s); return Err(e); }
                        };
                        if hit == *positive { pc += 1; true } else { false }
                    }
                }
            };

            if !matched {
                if let Some(entry) = scratch.bt.pop() {
                    match entry {
                        BtEntry::Branch {
                            pc: bpc,
                            sp: bsp,
                            caps_off,
                            prog_off,
                        } => {
                            pc = bpc;
                            sp = bsp;
                            scratch
                                .caps
                                .copy_from_slice(&scratch.bt_caps[caps_off..caps_off + cap_len]);
                            scratch
                                .prog
                                .copy_from_slice(&scratch.bt_prog[prog_off..prog_off + prog_len]);
                            scratch.bt_caps.truncate(caps_off);
                            scratch.bt_prog.truncate(prog_off);
                        }
                        BtEntry::Range {
                            pc: bpc,
                            sp_cur,
                            sp_min,
                            caps_off,
                            prog_off,
                        } => {
                            pc = bpc;
                            sp = sp_cur;
                            scratch
                                .caps
                                .copy_from_slice(&scratch.bt_caps[caps_off..caps_off + cap_len]);
                            scratch
                                .prog
                                .copy_from_slice(&scratch.bt_prog[prog_off..prog_off + prog_len]);
                            if sp_cur > sp_min {
                                let next_sp = if unicode_utf16 {
                                    sp_cur - input.decode_backward(sp_cur, true).1
                                } else {
                                    sp_cur - 1
                                };
                                scratch.bt.push(BtEntry::Range {
                                    pc: bpc,
                                    sp_cur: next_sp,
                                    sp_min,
                                    caps_off,
                                    prog_off,
                                });
                            } else {
                                scratch.bt_caps.truncate(caps_off);
                                scratch.bt_prog.truncate(prog_off);
                            }
                        }
                    }
                } else {
                    return Ok(false);
                }
            }
        }
    }
}

#[inline(always)]
pub(crate) fn charge_steps(steps_left: &mut usize, units: usize) -> Result<(), RegExpError> {
    if units > *steps_left {
        *steps_left = 0;
        return Err(RegExpError::BudgetExceeded);
    }
    *steps_left -= units;
    Ok(())
}

#[inline(always)]
fn push_range(
    scratch: &mut ExecScratch,
    pc: usize,
    sp_cur: usize,
    sp_min: usize,
) -> Result<(), RegExpError> {
    if scratch.bt.len() >= MAX_BT_STACK {
        return Err(RegExpError::StackOverflow);
    }
    let caps_off = scratch.bt_caps.len();
    let prog_off = scratch.bt_prog.len();
    scratch.bt_caps.extend_from_slice(&scratch.caps);
    scratch.bt_prog.extend_from_slice(&scratch.prog);
    scratch.bt.push(BtEntry::Range {
        pc,
        sp_cur,
        sp_min,
        caps_off,
        prog_off,
    });
    Ok(())
}
