//! Intra-basic-block cell load/store forwarding and CSE.
//!
//! Eliminates redundant `LoadCell` instructions after `StoreCell` or repeated
//! `LoadCell` instructions within a single straight-line basic block, while
//! remaining sound across control flow, exception handler boundaries, and
//! non-private cell mutations.

use crate::pool::FxHashMap;

use ibex_bc::Opcode;

use crate::ir::{Instruction, Ir, Registers, operands};

#[derive(Clone)]
enum CellState {
    /// Cell currently holds the value stored from `src_reg` when `reg_ver[src_reg] == src_ver`.
    Stored { src_reg: u8, src_ver: usize },
    /// Cell was loaded at `first_idx` into `first_dst` (when `reg_ver[first_dst] == first_ver`).
    Loaded {
        first_idx: usize,
        first_dst: u8,
        first_ver: usize,
    },
}

enum Action {
    Delete,
    ReplaceMov { dst: u8, src: u8 },
    RedirectLoad { cached: u8, orig_dst: u8 },
}

/// Forward `StoreCell -> LoadCell` and reuse repeated `LoadCell`s within each
/// basic block. `private_cells` marks cell registers (distinct upvalue slots in
/// a resumable driver) that no other live closure can observe or mutate.
pub(crate) fn optimize_cells(ir: &mut Ir, private_cells: Registers, max_regs: &mut u16) {
    let base_regs = *max_regs;
    let original = std::mem::take(&mut ir.instructions);
    let orig_spans = std::mem::take(&mut ir.spans);
    let mut output = Vec::with_capacity(original.len());
    let mut out_spans = Vec::with_capacity(orig_spans.len());
    let mut block: Vec<(Instruction, Option<u32>)> = Vec::new();

    for (index, instruction) in original.into_iter().enumerate() {
        let span = orig_spans.get(index).copied().flatten();
        let is_block_end = match &instruction {
            Instruction::Bytes(b) if !b.is_empty() => matches!(
                Opcode::from_u8(b[0]).unwrap(),
                Opcode::Call
                    | Opcode::Call0
                    | Opcode::Call1
                    | Opcode::Call2
                    | Opcode::Call3
                    | Opcode::CallProp0
                    | Opcode::CallProp1
                    | Opcode::CallProp2
                    | Opcode::CallProp0_8
                    | Opcode::CallProp1_8
                    | Opcode::CallProp2_8
                    | Opcode::CallThis0
                    | Opcode::CallThis1
                    | Opcode::CallThis2
                    | Opcode::RequireObject
                    | Opcode::IterOpen
                    | Opcode::IterClose
                    | Opcode::DefineOwn
                    | Opcode::Construct
                    | Opcode::CallBuiltin
                    | Opcode::Ret
                    | Opcode::RetUndef
                    | Opcode::Throw
                    | Opcode::ThrowError
                    | Opcode::ThrowError8
            ),
            Instruction::Bytes(_) => false,
            Instruction::Branch { .. } | Instruction::Label(_) => true,
        };
        if is_block_end {
            optimize_cell_block(&mut block, &mut output, &mut out_spans, private_cells, base_regs, max_regs);
            output.push(instruction);
            out_spans.push(span);
        } else {
            block.push((instruction, span));
        }
    }
    optimize_cell_block(&mut block, &mut output, &mut out_spans, private_cells, base_regs, max_regs);
    ir.instructions = output;
    ir.spans = out_spans;
}

/// Ops that cannot invoke user JS (getters, proxies, `valueOf`, `toString`) or mutate any cell.
fn is_cell_transparent(op: Opcode) -> bool {
    use Opcode::*;
    matches!(
        op,
        Mov | LoadUndef
            | LoadNull
            | LoadTrue
            | LoadFalse
            | LoadZero
            | LoadOne
            | LoadI8
            | LoadI16
            | LoadI32
            | LoadConstF64
            | LoadStr
            | LoadStr8
            | LoadStr16
            | LoadGlobal
            | LoadThis
            | GetUpval
            | GetUpvals
            | Not
            | TypeOf
            | StrictEq
            | StrictNeq
            | AddN
            | SubN
            | MulN
            | DivN
            | NewObject
            | NewObjectWithBuffer
            | NewObjectWithBuffer8
            | NewArray
            | NewArray8
            | NewArrayWithBuffer
            | NewArrayWithBuffer8
            | PutOwnBySlot
            | NewClosure
            | NewClosure0
            | NewClosure0_8
            | NewClosure8
            | NewClosure1
            | NewClosure1_8
            | SetClosureUpval
            | LoadCell
    )
}

fn optimize_cell_block(
    block: &mut Vec<(Instruction, Option<u32>)>,
    output: &mut Vec<Instruction>,
    out_spans: &mut Vec<Option<u32>>,
    private_cells: Registers,
    base_regs: u16,
    max_regs: &mut u16,
) {
    if block.is_empty() {
        return;
    }
    // Fast-skip blocks with no `LoadCell` or `StoreCell` (only those opcodes can ever
    // record an optimization `Action`; avoids 2 KB `reg_ver` memset + map overhead).
    //
    // @ref LLP 0007.014#23-zero-dep-fxhashmap--block-fast-skips-in-ibex-compile-poolrs-optrs-peepholers-factsrs-scopers-lowerrs — fast-skip cell-free blocks
    let has_cell_access = block.iter().any(|(instruction, _)| {
        matches!(
            instruction,
            Instruction::Bytes(b)
                if !b.is_empty()
                    && (b[0] == Opcode::LoadCell as u8 || b[0] == Opcode::StoreCell as u8)
        )
    });
    if !has_cell_access {
        for (instruction, span) in block.drain(..) {
            output.push(instruction);
            out_spans.push(span);
        }
        return;
    }

    let mut next_cache_reg = base_regs;
    let mut reg_ver = [0usize; 256];
    let mut cells: FxHashMap<u8, CellState> = FxHashMap::default();
    // Maps first_idx of a LoadCell -> allocated cache register (if first_dst was clobbered before reuse).
    let mut cached_loads: FxHashMap<usize, u8> = FxHashMap::default();
    let mut actions: FxHashMap<usize, Action> = FxHashMap::default();

    for (idx, (instruction, _)) in block.iter().enumerate() {
        let Instruction::Bytes(b) = instruction else {
            unreachable!()
        };
        if b.is_empty() {
            continue;
        }
        let op = Opcode::from_u8(b[0]).unwrap();

        match op {
            Opcode::LoadCell => {
                let dst = b[1];
                let cell = b[2];
                let existing = cells.get(&cell).cloned();
                cells.remove(&dst);
                match existing {
                    Some(CellState::Stored { src_reg, src_ver })
                        if reg_ver[src_reg as usize] == src_ver =>
                    {
                        actions.insert(idx, Action::ReplaceMov { dst, src: src_reg });
                        if dst != src_reg {
                            reg_ver[dst as usize] += 1;
                        }
                    }
                    Some(CellState::Loaded {
                        first_idx,
                        first_dst,
                        first_ver,
                    }) => {
                        if reg_ver[first_dst as usize] == first_ver {
                            actions.insert(idx, Action::ReplaceMov { dst, src: first_dst });
                            if dst != first_dst {
                                reg_ver[dst as usize] += 1;
                            }
                        } else if let Some(&cached) = cached_loads.get(&first_idx) {
                            actions.insert(idx, Action::ReplaceMov { dst, src: cached });
                            if dst != cached {
                                reg_ver[dst as usize] += 1;
                            }
                        } else if next_cache_reg < 256 {
                            let cached = next_cache_reg as u8;
                            next_cache_reg += 1;
                            if next_cache_reg > *max_regs {
                                *max_regs = next_cache_reg;
                            }
                            cached_loads.insert(first_idx, cached);
                            actions.insert(
                                first_idx,
                                Action::RedirectLoad {
                                    cached,
                                    orig_dst: first_dst,
                                },
                            );
                            actions.insert(idx, Action::ReplaceMov { dst, src: cached });
                            reg_ver[dst as usize] += 1;
                        } else {
                            reg_ver[dst as usize] += 1;
                            cells.insert(
                                cell,
                                CellState::Loaded {
                                    first_idx: idx,
                                    first_dst: dst,
                                    first_ver: reg_ver[dst as usize],
                                },
                            );
                        }
                    }
                    _ => {
                        reg_ver[dst as usize] += 1;
                        if dst != cell {
                            cells.insert(
                                cell,
                                CellState::Loaded {
                                    first_idx: idx,
                                    first_dst: dst,
                                    first_ver: reg_ver[dst as usize],
                                },
                            );
                        }
                    }
                }
            }
            Opcode::StoreCell => {
                let cell = b[1];
                let val = b[2];
                let already_holds = match cells.get(&cell) {
                    Some(CellState::Stored { src_reg, src_ver }) => {
                        *src_reg == val && reg_ver[val as usize] == *src_ver
                    }
                    Some(CellState::Loaded {
                        first_dst,
                        first_ver,
                        ..
                    }) => *first_dst == val && reg_ver[val as usize] == *first_ver,
                    None => false,
                };
                if already_holds {
                    actions.insert(idx, Action::Delete);
                } else {
                    if !private_cells.contains(cell) {
                        // A non-private cell write could alias another non-private cell register.
                        cells.retain(|&c, _| private_cells.contains(c));
                    }
                    cells.insert(
                        cell,
                        CellState::Stored {
                            src_reg: val,
                            src_ver: reg_ver[val as usize],
                        },
                    );
                }
            }
            Opcode::NewCell => {
                let dst = b[1];
                let src = b[2];
                let src_ver = reg_ver[src as usize];
                reg_ver[dst as usize] += 1;
                cells.remove(&dst);
                if dst != src {
                    cells.insert(dst, CellState::Stored { src_reg: src, src_ver });
                }
            }
            _ => {
                if !is_cell_transparent(op) {
                    // Non-private cells may be mutated by getters/proxies/valueOf.
                    // Private resumable driver cells cannot be reached by any other function.
                    cells.retain(|&c, _| private_cells.contains(c));
                }
                if let (_, Some(write)) = operands(b) {
                    let wreg = b[write];
                    reg_ver[wreg as usize] += 1;
                    // If a register holding a cell pointer is overwritten, drop its entry.
                    cells.remove(&wreg);
                }
            }
        }
    }

    for (idx, (mut instruction, span)) in block.drain(..).enumerate() {
        match actions.remove(&idx) {
            Some(Action::Delete) => {}
            Some(Action::ReplaceMov { dst, src }) => {
                if dst != src {
                    output.push(Instruction::Bytes(vec![Opcode::Mov as u8, dst, src]));
                    out_spans.push(span);
                }
            }
            Some(Action::RedirectLoad { cached, orig_dst }) => {
                let Instruction::Bytes(b) = &mut instruction else {
                    unreachable!()
                };
                b[1] = cached;
                output.push(instruction);
                out_spans.push(span);
                if orig_dst != cached {
                    output.push(Instruction::Bytes(vec![Opcode::Mov as u8, orig_dst, cached]));
                    out_spans.push(span);
                }
            }
            None => {
                output.push(instruction);
                out_spans.push(span);
            }
        }
    }
}

/// Extended-basic-block store-to-load forwarding for fresh `NewObjectWithBuffer` and
/// `NewArrayWithBuffer` literals, including escaping literals (`LLP 0024.002` §2.3).
///
/// Walks from each allocation through straight-line code and fall-throughs of strictly pure
/// conditional branches (`JStrictEq`, `JStrictNeq`, `JFalse`, `JTrue`) up to the next `Label`.
/// Uses an escape-aware mutation barrier: before `obj_reg` first escapes, unrelated instructions
/// cannot mutate it; once `obj_reg` escapes via `Mov`/`StoreCell`, only strictly non-invoking,
/// non-mutating opcodes are crossed (never `*N` arithmetic that can invoke `valueOf`).
///
/// @ref LLP 0024.002#23-extended-basic-block-fresh-literal-store-to-load-forwarding-cratesibex-compilesrcoptrs — fresh-literal store-to-load forwarding
pub(crate) fn forward_fresh_literals(
    ir: &mut Ir,
    module: &mut ibex_bc::ModuleBuilder,
    max_regs: &mut u16,
) -> bool {
    #[derive(Clone)]
    enum LitSlot {
        Const(ibex_bc::LiteralConst),
        Reg { reg: u8, put_idx: usize },
    }

    let count = ir.instructions.len();
    if count == 0 {
        return false;
    }

    let mut replacements: FxHashMap<usize, Vec<u8>> = FxHashMap::default();
    let mut insert_before: FxHashMap<usize, Vec<Vec<u8>>> = FxHashMap::default();
    let mut next_snap_reg = *max_regs;

    for alloc_idx in 0..count {
        let (is_obj_lit, obj_reg, tid) = match &ir.instructions[alloc_idx] {
            Instruction::Bytes(b)
                if b.len() >= 4 && b[0] == Opcode::NewObjectWithBuffer as u8 =>
            {
                (true, b[1], u16::from_le_bytes([b[2], b[3]]))
            }
            Instruction::Bytes(b)
                if b.len() >= 4 && b[0] == Opcode::NewArrayWithBuffer as u8 =>
            {
                (false, b[1], u16::from_le_bytes([b[2], b[3]]))
            }
            _ => continue,
        };

        let mut atom_to_slot: FxHashMap<u16, usize> = FxHashMap::default();
        let mut slot_vals: Vec<LitSlot> = if is_obj_lit {
            let Some(entries) = module.obj_template_entries(tid) else {
                continue;
            };
            if entries.is_empty() || entries.len() >= 256 {
                continue;
            }
            let mut valid = true;
            for (slot_idx, &(str_id, _)) in entries.iter().enumerate() {
                let Ok(atom) = u16::try_from(str_id) else {
                    valid = false;
                    break;
                };
                if module.is_proto_key_str(str_id)
                    || atom_to_slot.insert(atom, slot_idx).is_some()
                {
                    valid = false;
                    break;
                }
            }
            if !valid {
                continue;
            }
            entries.iter().map(|&(_, lit)| LitSlot::Const(lit)).collect()
        } else {
            let Some(entries) = module.arr_template_entries(tid) else {
                continue;
            };
            if entries.is_empty() || entries.len() >= 256 {
                continue;
            }
            entries.iter().map(|&lit| LitSlot::Const(lit)).collect()
        };

        let mut has_escaped = false;
        let mut snapshots: FxHashMap<usize, (u8, u8)> = FxHashMap::default();
        let mut get_repls: Vec<(usize, u8, LitSlot)> = Vec::new();
        let mut local_next_snap = next_snap_reg;

        for k in (alloc_idx + 1)..count {
            match &ir.instructions[k] {
                Instruction::Label(_) => break,
                Instruction::Branch { op, .. } => {
                    if matches!(
                        op,
                        Opcode::JStrictEq | Opcode::JStrictNeq | Opcode::JFalse | Opcode::JTrue
                    ) {
                        continue;
                    }
                    break;
                }
                Instruction::Bytes(b) if b.is_empty() => continue,
                Instruction::Bytes(b) => {
                    let op = Opcode::from_u8(b[0]).unwrap();
                    if matches!(
                        op,
                        Opcode::Ret
                            | Opcode::RetUndef
                            | Opcode::Throw
                            | Opcode::ThrowError
                            | Opcode::ThrowError8
                    ) {
                        break;
                    }
                    let range_reads_obj = if matches!(op, Opcode::Call | Opcode::Construct) {
                        let start = b[2] as usize;
                        let end = start + 2 + b[3] as usize;
                        (start..end).contains(&(obj_reg as usize))
                    } else if op == Opcode::CallBuiltin {
                        let start = b[4] as usize;
                        let end = start + b[5] as usize;
                        (start..end).contains(&(obj_reg as usize))
                    } else {
                        false
                    };
                    if range_reads_obj {
                        break;
                    }

                    let (reads, write) = operands(b);
                    let reads_obj = reads.iter().any(|&pos| b[pos] == obj_reg);

                    if reads_obj {
                        if is_obj_lit
                            && op == Opcode::PutOwnBySlot
                            && b[1] == obj_reg
                            && b[3] != obj_reg
                            && (b[2] as usize) < slot_vals.len()
                        {
                            slot_vals[b[2] as usize] = LitSlot::Reg {
                                reg: b[3],
                                put_idx: k,
                            };
                        } else if !is_obj_lit
                            && matches!(op, Opcode::PutByIdx | Opcode::PutByIdx16)
                            && b[1] == obj_reg
                            && b[2] != obj_reg
                        {
                            let idx = if op == Opcode::PutByIdx {
                                b[3] as usize
                            } else {
                                u16::from_le_bytes([b[3], b[4]]) as usize
                            };
                            if idx < slot_vals.len() {
                                slot_vals[idx] = LitSlot::Reg {
                                    reg: b[2],
                                    put_idx: k,
                                };
                            } else {
                                break;
                            }
                        } else if is_obj_lit
                            && op == Opcode::GetById
                            && b[2] == obj_reg
                            && !replacements.contains_key(&k)
                        {
                            let atom = u16::from_le_bytes([b[3], b[4]]);
                            let Some(&slot_idx) = atom_to_slot.get(&atom) else {
                                break;
                            };
                            get_repls.push((k, b[1], slot_vals[slot_idx].clone()));
                        } else if !is_obj_lit
                            && matches!(op, Opcode::GetByIdx | Opcode::GetByIdx16)
                            && b[2] == obj_reg
                            && !replacements.contains_key(&k)
                        {
                            let idx = if op == Opcode::GetByIdx {
                                b[3] as usize
                            } else {
                                u16::from_le_bytes([b[3], b[4]]) as usize
                            };
                            if idx < slot_vals.len() {
                                get_repls.push((k, b[1], slot_vals[idx].clone()));
                            } else {
                                break;
                            }
                        } else if matches!(
                            op,
                            Opcode::StrictEq | Opcode::StrictNeq | Opcode::Not | Opcode::TypeOf
                        ) {
                            // Pure identity/type checks neither mutate nor escape `obj_reg`.
                        } else if matches!(op, Opcode::Mov | Opcode::StoreCell) {
                            has_escaped = true;
                        } else {
                            break;
                        }
                    } else if has_escaped {
                        // Once `obj_reg` has escaped, stop at ANY instruction that could run user
                        // code or mutate any object (explicitly excludes `*N` arithmetic ops!).
                        let strictly_pure = matches!(
                            op,
                            Opcode::Mov
                                | Opcode::LoadCell
                                | Opcode::StoreCell
                                | Opcode::LoadUndef
                                | Opcode::LoadNull
                                | Opcode::LoadTrue
                                | Opcode::LoadFalse
                                | Opcode::LoadZero
                                | Opcode::LoadOne
                                | Opcode::LoadI8
                                | Opcode::LoadI16
                                | Opcode::LoadI32
                                | Opcode::LoadConstF64
                                | Opcode::LoadStr
                                | Opcode::LoadStr8
                                | Opcode::LoadStr16
                                | Opcode::StrictEq
                                | Opcode::StrictNeq
                                | Opcode::Not
                                | Opcode::TypeOf
                        );
                        if !strictly_pure {
                            break;
                        }
                    }

                    if let Some(wpos) = write {
                        let wreg = b[wpos];
                        if wreg == obj_reg {
                            break;
                        }
                        let mut snap_oom = false;
                        for sv in &mut slot_vals {
                            if let LitSlot::Reg { reg, put_idx } = sv
                                && *reg == wreg
                            {
                                if let Some(&(snap_r, _)) = snapshots.get(put_idx) {
                                    *reg = snap_r;
                                } else if local_next_snap < 256 {
                                    let snap_r = local_next_snap as u8;
                                    local_next_snap += 1;
                                    snapshots.insert(*put_idx, (snap_r, *reg));
                                    *reg = snap_r;
                                } else {
                                    snap_oom = true;
                                    break;
                                }
                            }
                        }
                        if snap_oom {
                            break;
                        }
                    }
                }
            }
        }

        if get_repls.is_empty() {
            continue;
        }

        let mut used_snaps: FxHashMap<usize, (u8, u8)> = FxHashMap::default();
        let mut encoded = Vec::with_capacity(get_repls.len());
        let mut encode_ok = true;
        for (get_idx, dst, val) in get_repls {
            let bytes = match val {
                LitSlot::Const(lit) => crate::opt::encode_literal_const(dst, lit, module),
                LitSlot::Reg { reg, put_idx } => {
                    let actual = if let Some(&(s, orig)) = snapshots.get(&put_idx) {
                        used_snaps.insert(put_idx, (s, orig));
                        s
                    } else {
                        reg
                    };
                    Some(vec![Opcode::Mov as u8, dst, actual])
                }
            };
            if let Some(bytes) = bytes {
                encoded.push((get_idx, bytes));
            } else {
                encode_ok = false;
                break;
            }
        }
        if !encode_ok {
            continue;
        }

        if !used_snaps.is_empty() {
            next_snap_reg = local_next_snap;
            for (put_idx, (snap_r, orig_val)) in used_snaps {
                insert_before
                    .entry(put_idx)
                    .or_default()
                    .push(vec![Opcode::Mov as u8, snap_r, orig_val]);
            }
        }
        for (get_idx, bytes) in encoded {
            replacements.insert(get_idx, bytes);
        }
    }

    if replacements.is_empty() {
        return false;
    }

    *max_regs = (*max_regs).max(next_snap_reg);
    let extra: usize = insert_before.values().map(Vec::len).sum();
    let old_insts = std::mem::take(&mut ir.instructions);
    let old_spans = std::mem::take(&mut ir.spans);
    let mut new_insts = Vec::with_capacity(old_insts.len() + extra);
    let mut new_spans = Vec::with_capacity(old_spans.len() + extra);
    for (idx, inst) in old_insts.into_iter().enumerate() {
        let span = old_spans.get(idx).copied().flatten();
        if let Some(snaps) = insert_before.remove(&idx) {
            for sb in snaps {
                new_insts.push(Instruction::Bytes(sb));
                new_spans.push(span);
            }
        }
        if let Some(rep) = replacements.remove(&idx) {
            new_insts.push(Instruction::Bytes(rep));
        } else {
            new_insts.push(inst);
        }
        new_spans.push(span);
    }
    ir.instructions = new_insts;
    ir.spans = new_spans;
    true
}
