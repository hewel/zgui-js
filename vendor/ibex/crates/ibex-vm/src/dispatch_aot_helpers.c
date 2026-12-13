/*
 * Shared module-independent AOT compact IC / call / construct / OOL value helpers.
 * Compiled once into `libibex_dispatch.a` / `libibex_aot_rt.a` with `-ffunction-sections`
 * so per-module AOT `.c` files do not re-emit ~420 lines of identical runtime helpers
 * and `ld -dead_strip` drops unused helpers in `--aot-size` binaries.
 *
 * @ref LLP 0024.003#21-move-module-independent-aot-compactcold-helpers-into-libibex_aot_rta-cratesibex-vmsrcdispatch_aot_helpersc-dispatch_abih-cratesibex-aotsrcemit_icrs-librs — shared AOT runtime helpers
 */
#include "dispatch_abi.h"
#include "dispatch_fast_inline.h"
#include <string.h>

uint32_t ibex_aot_ool_truthy(VmState *vm, const uint8_t *cage, uint64_t v) {
    return inline_truthy(vm, cage, v);
}

void ibex_aot_ool_wb(VmState *vm, uint8_t *cage, uint32_t off, uint32_t sv) {
    check_write_barrier(vm, cage, off, sv);
}

/* Value operations whose inline form costs hundreds of bytes per AOT call site. */
uint64_t ibex_aot_ool_unpack_sv(const uint8_t *cage, uint32_t sv) {
    return unpack_sv(cage, sv);
}

uint32_t ibex_aot_str_eq(VmState *vm, const uint8_t *cage, uint64_t a, uint64_t b) {
    return inline_str_strict_eq(vm, cage, a, b);
}

uint64_t ibex_aot_typeof(const VmState *vm, const uint8_t *cage, uint64_t v) {
    return inline_typeof_val(vm, cage, v);
}

int ibex_aot_in_dense_array(const VmState *vm, const uint8_t *cage, uint64_t kv, uint64_t ov) {
    return inline_in_dense_array(vm, cage, kv, ov);
}

/* ToNumber of two primitives that need no string or BigInt conversion; both outputs are always set. */
int ibex_aot_prims_to_f64(uint64_t a, uint64_t b, double *out_a, double *out_b) {
    *out_a = *out_b = 0.0;
    return inline_prim_to_f64(a, out_a) && inline_prim_to_f64(b, out_b);
}

/* `a + b` for primitives that are not both numbers: ToNumber addition or a short string concat. */
int ibex_aot_try_add(VmState *vm, uint8_t *cage, uint64_t a, uint64_t b, uint64_t *out) {
    double da, db;
    if (ibex_aot_prims_to_f64(a, b, &da, &db)) {
        *out = f64_to_u64(da + db);
        return 1;
    }
    return inline_short_ascii_concat(vm, cage, a, b, out);
}

int ibex_aot_get_callee(
    const VmState *vm,
    const uint8_t *cage,
    uint64_t ov,
    uint16_t atom_id,
    const Pic4 *pic,
    uint64_t *out_val
) {
    return inline_pic_get_obj(vm, cage, ov, pic, out_val)
        || ibex_aot_compact_get_by_id(vm, cage, ov, atom_id, pic, out_val) == 1;
}

/* Store `v` into the SmallValue slot `slot_off` bytes into the cell at `off`. Returns 0, without
 * storing, when `v` needs a BoxedDouble and the nursery is full. */
int ibex_aot_store_slot(VmState *vm, uint8_t *cage, uint32_t off, uint32_t slot_off, uint64_t v) {
    uint32_t sv;
    if (__builtin_expect(!try_pack_sv_fast(vm, cage, v, &sv), 0)) return 0;
    memcpy(cage + off + slot_off, &sv, 4);
    check_write_barrier(vm, cage, off, sv);
    return 1;
}

/* Finish an `ibex_aot_store_slot` that returned 0. Boxing the double can move the target cell, so
 * it is reloaded from the caller's register file, where the caller has spilled it. */
int32_t ibex_aot_store_slot_slow(VmState *vm, CallFrame *fp, uint64_t site, uint64_t v) {
    vm->fp = fp;
    vm->cur_ip = vm->funcs[fp->fn_id].code + AOT_SITE_PC(site);
    uint32_t sv = ibex_slow_box_double(vm, u64_to_f64(v));
    if (__builtin_expect(vm->status != DISPATCH_OK, 0)) return vm->status;
    uint32_t off = (uint32_t)fp->regs[(site >> 40) & 0xffu];
    memcpy(vm->cage_base + off + AOT_SITE_X(site), &sv, 4);
    check_write_barrier(vm, vm->cage_base, off, sv);
    return DISPATCH_OK;
}

int ibex_aot_try_array_push(VmState *vm, uint8_t *cage, uint64_t arr, uint64_t v) {
    if (__builtin_expect((arr & PTAG_MASK) != PTAG_OBJECT, 0)) return 0;
    uint8_t *ar = cage + (uint32_t)arr;
    uint32_t m, len, st, pr;
    memcpy(&m, ar, 4);
    memcpy(&len, ar + 4, 4);
    memcpy(&st, ar + 12, 4);
    memcpy(&pr, ar + 16, 4);
    if (__builtin_expect((m & (0xffu | FLAG_FROZEN)) != CELL_ARRAY || pr != 0u, 0)) return 0;
    uint32_t ek = m >> 16, nl = len + 1u;
    if (st != 0u && (ek != 0u || v < FIRST_TAG_BITS)) {
        uint8_t *sp = cage + st;
        uint32_t cap;
        memcpy(&cap, sp + 4, 4);
        if (__builtin_expect(len >= cap, 0)) return 0;
        if (ek == 0u) memcpy(sp + 16 + (size_t)len * 8u, &v, 8);
        else if (!ibex_aot_store_slot(vm, cage, st, 16u + len * 4u, v)) return 0;
        memcpy(sp + 8, &nl, 4);
        memcpy(ar + 4, &nl, 4);
        return 1;
    }
    /* First push of a non-number: switch the empty array to SmallValue storage. */
    uint32_t sv;
    if (ek != 0u || len != 0u || vm->gc_stress || vm->nursery_ptr + 32u > vm->nursery_end || !pack_sv_noalloc(v, &sv)) return 0;
    uint32_t off = vm->nursery_ptr;
    vm->nursery_ptr = off + 32u;
    uint64_t w[4] = {
        (uint64_t)CELL_SV_ARRAY | (4ull << 32),
        1ull,
        (uint64_t)sv | ((uint64_t)SV_EMPTY << 32),
        (uint64_t)SV_EMPTY | ((uint64_t)SV_EMPTY << 32),
    };
    memcpy(cage + off, w, 32);
    m = (m & 0xffffu) | (1u << 16);
    memcpy(ar, &m, 4);
    memcpy(ar + 4, &nl, 4);
    memcpy(ar + 12, &off, 4);
    check_write_barrier(vm, cage, (uint32_t)arr, off);
    return 1;
}

/* Bump-allocate `size` bytes, or return 0 (never a valid cell offset). */
IBEX_ALWAYS_INLINE uint32_t aot_bump(VmState *vm, uint32_t size) {
    uint32_t off = vm->nursery_ptr;
    if (__builtin_expect(vm->gc_stress || off + size > vm->nursery_end, 0)) return 0u;
    vm->nursery_ptr = off + size;
    return off;
}

int ibex_aot_try_new_cell(VmState *vm, uint8_t *cage, uint64_t v, uint64_t *out) {
    /* Reserve the BoxedDouble (16 B) and the UpvalCell (16 B) together so neither can trigger GC. */
    if (__builtin_expect(vm->gc_stress || vm->nursery_ptr + 32u > vm->nursery_end, 0)) return 0;
    uint32_t sv = SV_UNDEFINED;
    (void)try_pack_sv_fast(vm, cage, v, &sv);
    uint32_t off = aot_bump(vm, 16u);
    uint64_t w[2] = { (uint64_t)CELL_UPVAL_CELL, (uint64_t)sv };
    memcpy(cage + off, w, 16);
    *out = PTAG_CELL | (uint64_t)off;
    return 1;
}

/* `uv` initializes the only upvalue when `nuv == 1`; with more, the caller stores them afterwards. */
int ibex_aot_try_new_closure(VmState *vm, uint8_t *cage, uint32_t fn_id, uint32_t nuv, uint64_t uv, uint64_t *out) {
    uint32_t sv;
    if (__builtin_expect(!pack_sv_noalloc(uv, &sv), 0)) return 0;
    uint32_t off = aot_bump(vm, (24u + nuv * 4u + 7u) & ~7u);
    if (__builtin_expect(off == 0u, 0)) return 0;
    uint8_t *p = cage + off;
    uint64_t w[3] = {
        (uint64_t)(CELL_CLOSURE | (nuv << 16)) | ((uint64_t)fn_id << 32),
        (uint64_t)vm->function_proto,
        (uint64_t)vm->cur_module_id << 32,
    };
    memcpy(p, w, 24);
    for (uint32_t i = 0; i < nuv; i++) memcpy(p + 24 + (size_t)i * 4u, &sv, 4);
    *out = PTAG_OBJECT | (uint64_t)off;
    return 1;
}

int ibex_aot_try_new_object(VmState *vm, uint8_t *cage, uint32_t icap, uint64_t *out) {
    uint32_t off = aot_bump(vm, (16u + icap * 4u + 7u) & ~7u);
    if (__builtin_expect(off == 0u, 0)) return 0;
    uint8_t *p = cage + off;
    uint64_t w[2] = {
        (uint64_t)(CELL_OBJECT | (icap << 16)) | ((uint64_t)vm->empty_shape_id << 32),
        (uint64_t)vm->object_proto << 32,
    };
    memcpy(p, w, 16);
    uint32_t emp = SV_EMPTY;
    for (uint32_t i = 0; i < icap; i++) memcpy(p + 16 + (size_t)i * 4u, &emp, 4);
    *out = PTAG_OBJECT | (uint64_t)off;
    return 1;
}

int ibex_aot_try_new_object_buf(VmState *vm, uint8_t *cage, uint32_t tid, uint64_t *out) {
    return inline_new_object_buf_fast(vm, cage, (uint16_t)tid, out);
}

int ibex_aot_try_new_array(VmState *vm, uint8_t *cage, uint32_t cap, uint64_t *out) {
    uint32_t da_size = 16u + cap * 8u;
    uint32_t off = aot_bump(vm, da_size + SIZE_ARRAY_CELL);
    if (__builtin_expect(off == 0u, 0)) return 0;
    uint64_t dw[2] = { (uint64_t)CELL_DOUBLE_ARRAY | ((uint64_t)cap << 32), 0u };
    uint64_t aw[3] = {
        (uint64_t)CELL_ARRAY,
        (uint64_t)vm->array_proto | ((uint64_t)off << 32),
        (uint64_t)vm->empty_shape_id << 32,
    };
    memcpy(cage + off, dw, 16);
    memcpy(cage + off + da_size, aw, 24);
    *out = PTAG_OBJECT | (uint64_t)(off + da_size);
    return 1;
}

int ibex_aot_try_new_array_buf(VmState *vm, uint8_t *cage, uint32_t tid, uint64_t *out) {
    return inline_new_array_buf_fast(vm, cage, (uint16_t)tid, out);
}

/* `.length` of typed arrays and `{ length }` objects; arrays and strings are handled at the call site. */
int ibex_aot_get_length(const VmState *vm, const uint8_t *cage, uint64_t v, uint64_t *out_val) {
    if ((v & PTAG_MASK) != PTAG_OBJECT) return 0;
    const uint8_t *o = cage + (uint32_t)v;
    uint64_t hdr;
    memcpy(&hdr, o, 8);
    uint32_t m = (uint32_t)hdr, k = m & 0xffu, w1 = (uint32_t)(hdr >> 32);
    if (k == CELL_TYPED_ARRAY && (m & FLAG_TA_AUTO_LEN) == 0u) {
        uint32_t ab, tp, ta_h;
        memcpy(&ab, o + 8, 4);
        memcpy(&tp, o + 32, 4);
        memcpy(&ta_h, o + 24, 4);
        if (ab == 0u || tp != 0u) return 0;
        uint32_t am, aept, el;
        const uint8_t *ep;
        memcpy(&am, cage + ab, 4);
        memcpy(&aept, cage + ab + 16, 4);
        if ((am & 0xffu) != CELL_ARRAY_BUFFER || (am & FLAG_AB_RESIZABLE) != 0u || aept != ta_h
            || !ept_resolve_buffer_ro(vm, aept, &ep, &el)) return 0;
        *out_val = f64_to_u64((double)w1);
        return 1;
    }
    if (k != CELL_OBJECT) return 0;
    if (w1 != 0u) {
        for (uint32_t i = 0; i < 4u; i++) {
            if (vm->obj_len_shapes[i] != w1) continue;
            uint32_t sl = vm->obj_len_slots[i], sv;
            if (sl >= (m >> 16)) break;
            memcpy(&sv, o + OFF_OBJ_SLOTS + (size_t)sl * 4u, 4);
            *out_val = unpack_sv(cage, sv);
            return 1;
        }
    }
    return ibex_aot_try_mega_get_key(vm, cage, o, w1, m >> 16, 0xffffffffu, out_val) == 1;
}

static __attribute__((always_inline)) inline void aot_fill_undef_fast(uint64_t *dst, uint32_t from, uint32_t to) {
    if (from >= to) return;
    uint32_t n = to - from;
    uint64_t *p = dst + from;
    uint64_t u = ETAG_UNDEFINED;
    while (n >= 8u) {
        p[0] = u; p[1] = u; p[2] = u; p[3] = u;
        p[4] = u; p[5] = u; p[6] = u; p[7] = u;
        p += 8;
        n -= 8u;
        /* Prevent Clang LoopIdiomRecognize from lowering short fills into _platform_memset_pattern16 PLT calls. */
        __asm__ volatile("" : "+r"(p) : : "memory");
    }
    switch (n) {
        case 7: p[6] = u; IBEX_FALLTHROUGH;
        case 6: p[5] = u; IBEX_FALLTHROUGH;
        case 5: p[4] = u; IBEX_FALLTHROUGH;
        case 4: p[3] = u; IBEX_FALLTHROUGH;
        case 3: p[2] = u; IBEX_FALLTHROUGH;
        case 2: p[1] = u; IBEX_FALLTHROUGH;
        case 1: p[0] = u; IBEX_FALLTHROUGH;
        default: break;
    }
}

int ibex_aot_try_mega_get_key(
    const VmState *vm,
    const uint8_t *cage,
    const uint8_t *o,
    uint32_t sh,
    uint32_t ic,
    uint32_t mkey,
    uint64_t *out_val
) {
    uint32_t base = ((sh * 2654435761u) ^ (mkey * 40503u)) & 4094u;
    const MegaGetEntry *me = &vm->mega_get[base];
    if (__builtin_expect(me->shape_id != sh || me->mod_key != mkey, 0)) {
        me = &vm->mega_get[base + 1u];
        if (__builtin_expect(me->shape_id != sh || me->mod_key != mkey, 0)) return 0;
    }
    uint32_t ke = me->kind_epoch, kd = ke & 0xffu, sl = me->slot;
    if (__builtin_expect(kd == PIC_OWN_INLINE || kd == PIC_OWN_OVERFLOW, 1)) {
        uint32_t rsl = (kd == PIC_OWN_INLINE) ? sl : (me->aux_u32 + sl);
        return inline_read_own_slot(cage, o, ic, rsl, out_val);
    } else if (kd == PIC_PROTO_INLINE && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
        uint32_t sv;
        memcpy(&sv, cage + me->aux_u32 + 16 + (size_t)sl * 4u, 4);
        *out_val = unpack_sv(cage, sv);
        return 1;
    } else if (kd == PIC_PROTO_OVERFLOW && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
        uint32_t ov, ovl, sv;
        memcpy(&ov, cage + me->aux_u32 + 8, 4);
        if (ov != 0u) {
            memcpy(&ovl, cage + ov + 8, 4);
            if (sl < ovl) {
                memcpy(&sv, cage + ov + 16 + (size_t)sl * 4u, 4);
                *out_val = unpack_sv(cage, sv);
                return 1;
            }
        }
    } else if (kd == PIC_ABSENT && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
        *out_val = ETAG_UNDEFINED;
        return 1;
    } else if (kd == PIC_OWN_GETTER || (kd == PIC_PROTO_GETTER && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu))) {
        const uint8_t *h = (kd == PIC_OWN_GETTER) ? o : (cage + me->aux_u32);
        uint32_t hm, acc_sv;
        memcpy(&hm, h, 4);
        uint32_t hic = hm >> 16;
        if (sl < hic) {
            memcpy(&acc_sv, h + 16 + (size_t)sl * 4u, 4);
        } else {
            uint32_t ov, ovl;
            memcpy(&ov, h + 8, 4);
            if (ov == 0u) return 0;
            memcpy(&ovl, cage + ov + 8, 4);
            if (sl - hic >= ovl) return 0;
            memcpy(&acc_sv, cage + ov + 16 + (size_t)(sl - hic) * 4u, 4);
        }
        if ((acc_sv & STAG_MASK) == STAG_CELL) {
            uint32_t gsv;
            memcpy(&gsv, cage + (acc_sv & ~7u) + 16, 4);
            if (gsv == SV_UNDEFINED) { *out_val = ETAG_UNDEFINED; return 1; }
            if ((gsv & STAG_MASK) == STAG_OBJECT) { *out_val = PTAG_OBJECT | (uint64_t)(gsv & ~7u); return 2; }
        }
    }
    return 0;
}

static inline int aot_try_mega_get(
    const VmState *vm,
    const uint8_t *cage,
    const uint8_t *o,
    uint32_t sh,
    uint32_t ic,
    uint16_t atom_id,
    uint64_t *out_val
) {
    return ibex_aot_try_mega_get_key(vm, cage, o, sh, ic, (vm->cur_module_id << 16) | (uint32_t)atom_id, out_val);
}

int ibex_aot_cold_pic_get_extra(
    const VmState *vm,
    const uint8_t *cage,
    const uint8_t *o,
    uint32_t sh,
    uint32_t ic,
    uint16_t atom_id,
    const Pic4 *pic,
    uint64_t *out_val
) {
    for (int k = 0; k < 4; k++) {
        if (pic->entries[k].shape_id == sh) {
            uint32_t ke = pic->entries[k].kind_epoch, kd = ke & 0xffu, sl = pic->entries[k].slot;
            if (kd == PIC_OWN_INLINE || kd == PIC_OWN_OVERFLOW) {
                uint32_t rsl = (kd == PIC_OWN_INLINE) ? sl : (pic->entries[k].aux_u32 + sl);
                return inline_read_own_slot(cage, o, ic, rsl, out_val);
            } else if (kd == PIC_PROTO_INLINE && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
                uint32_t sv;
                memcpy(&sv, cage + pic->entries[k].aux_u32 + 16 + (size_t)sl * 4u, 4);
                *out_val = unpack_sv(cage, sv);
                return 1;
            } else if (kd == PIC_PROTO_OVERFLOW && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
                uint32_t ov, ovl, sv;
                memcpy(&ov, cage + pic->entries[k].aux_u32 + 8, 4);
                if (ov != 0u) {
                    memcpy(&ovl, cage + ov + 8, 4);
                    if (sl < ovl) {
                        memcpy(&sv, cage + ov + 16 + (size_t)sl * 4u, 4);
                        *out_val = unpack_sv(cage, sv);
                        return 1;
                    }
                }
            } else if (kd == PIC_ABSENT && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
                *out_val = ETAG_UNDEFINED;
                return 1;
            } else if (kd == PIC_OWN_GETTER || (kd == PIC_PROTO_GETTER && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu))) {
                const uint8_t *h = (kd == PIC_OWN_GETTER) ? o : (cage + pic->entries[k].aux_u32);
                uint32_t hm, acc_sv;
                memcpy(&hm, h, 4);
                uint32_t hic = hm >> 16;
                if (sl < hic) {
                    memcpy(&acc_sv, h + 16 + (size_t)sl * 4u, 4);
                } else {
                    uint32_t ov, ovl;
                    memcpy(&ov, h + 8, 4);
                    if (ov == 0u) return 0;
                    memcpy(&ovl, cage + ov + 8, 4);
                    if (sl - hic >= ovl) return 0;
                    memcpy(&acc_sv, cage + ov + 16 + (size_t)(sl - hic) * 4u, 4);
                }
                if ((acc_sv & STAG_MASK) == STAG_CELL) {
                    uint32_t gsv;
                    memcpy(&gsv, cage + (acc_sv & ~7u) + 16, 4);
                    if (gsv == SV_UNDEFINED) { *out_val = ETAG_UNDEFINED; return 1; }
                    if ((gsv & STAG_MASK) == STAG_OBJECT) { *out_val = PTAG_OBJECT | (uint64_t)(gsv & ~7u); return 2; }
                }
            } else if (kd == PIC_DATAVIEW_BYTE_LEN && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
                if (ic >= 3u) {
                    uint32_t sv0, sv2;
                    memcpy(&sv0, o + 16, 4);
                    memcpy(&sv2, o + 24, 4);
                    if ((sv0 & STAG_MASK) == STAG_OBJECT) {
                        const uint8_t *ab = cage + (sv0 & ~7u);
                        uint32_t abm, abh;
                        memcpy(&abm, ab, 4);
                        memcpy(&abh, ab + 16, 4);
                        const uint8_t *_ep;
                        uint32_t _el;
                        if ((abm & 0xffu) == CELL_ARRAY_BUFFER && (abm & FLAG_AB_RESIZABLE) == 0u
                            && ept_resolve_buffer_ro(vm, abh, &_ep, &_el)) {
                            *out_val = unpack_sv(cage, sv2);
                            return 1;
                        }
                    }
                }
            }
            return 0;
        }
    }
    return aot_try_mega_get(vm, cage, o, sh, ic, atom_id, out_val);
}

int ibex_aot_cold_pic_put_poly(
    VmState *vm,
    uint8_t *cage,
    uint32_t off,
    uint32_t sh,
    uint32_t ic,
    uint32_t atom_id,
    const Pic4 *pic,
    uint64_t val
) {
    uint32_t ke = 0u, kd = 0u, sl = 0u, aux = 0u;
    int found = 0;
    for (int k = 0; k < 4; k++) {
        if (pic->entries[k].shape_id == sh) {
            ke = pic->entries[k].kind_epoch;
            kd = ke & 0xffu;
            sl = pic->entries[k].slot;
            aux = pic->entries[k].aux_u32;
            found = 1;
            break;
        }
    }
    if (!found && pic->entries[3].shape_id != 0u) {
        uint32_t mkey = (vm->cur_module_id << 16) | atom_id;
        const MegaGetEntry *mp = &vm->mega_put[((sh * 2654435761u) ^ (mkey * 40503u)) & 1023u];
        if (mp->shape_id == sh && mp->mod_key == mkey) {
            ke = mp->kind_epoch;
            kd = ke & 0xffu;
            sl = mp->slot;
            aux = mp->aux_u32;
            found = 1;
        }
    }
    if (!found) return 0;
    if (kd == PIC_OWN_INLINE || kd == PIC_OWN_OVERFLOW) {
        uint32_t rsl = (kd == PIC_OWN_INLINE) ? sl : (aux + sl), sv;
        if (!try_pack_sv_fast(vm, cage, val, &sv)) return 0;
        if (rsl < ic) {
            memcpy(cage + off + 16 + (size_t)rsl * 4u, &sv, 4);
            check_write_barrier(vm, cage, off, sv);
            return 1;
        }
        uint32_t ovf;
        memcpy(&ovf, cage + off + 8, 4);
        if (ovf != 0u) {
            uint32_t ovl;
            memcpy(&ovl, cage + ovf + 8, 4);
            if ((rsl - ic) < ovl) {
                memcpy(cage + ovf + 16 + (size_t)(rsl - ic) * 4u, &sv, 4);
                check_write_barrier(vm, cage, ovf, sv);
                return 1;
            }
        }
    } else if (kd == PIC_ADD_INLINE && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu) && __builtin_expect(sl < ic, 1)) {
        uint32_t sv;
        if (!try_pack_sv_fast(vm, cage, val, &sv)) return 0;
        uint8_t *o2 = cage + off;
        memcpy(o2 + 16 + (size_t)sl * 4u, &sv, 4);
        memcpy(o2 + 4, &aux, 4);
        check_write_barrier(vm, cage, off, sv);
        return 1;
    } else if (kd == PIC_ADD_OVERFLOW && (ke >> 8) == (vm->proto_epoch & 0x00ffffffu)) {
        return ibex_try_put_add_overflow(vm, cage, off, cage + off, ic, sl, aux, val);
    }
    return 0;
}

int ibex_aot_pic_get_synth_cell(
    const VmState *vm,
    const uint8_t *cage,
    const uint8_t *o,
    uint64_t ohdr,
    const Pic4 *pic,
    uint64_t *out_val
) {
    uint32_t meta = (uint32_t)ohdr, kind = meta & 0xffu, synth = 0u;
    if (kind == CELL_ARRAY) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 16, 4);
        if (props != 0u) {
            if (inline_pic_get_own_props(cage, props, pic, out_val)) return 1;
            if (proto == vm->array_proto) {
                uint32_t psh;
                memcpy(&psh, cage + props + 4, 4);
                if (psh < 0x80000000u) synth = psh | 0x80000000u;
            }
        } else if (proto == vm->array_proto) synth = SYNTH_SHAPE_ARRAY;
    } else if (kind == CELL_MAP) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 16, 4);
        if (props == 0u && proto == vm->map_proto) synth = SYNTH_SHAPE_MAP;
    } else if (kind == CELL_SET) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 16, 4);
        if (props == 0u && proto == vm->set_proto) synth = SYNTH_SHAPE_SET;
    } else if (kind == CELL_REGEXP) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 24, 4);
        if (props == 0u && proto == vm->regexp_proto) synth = SYNTH_SHAPE_REGEXP;
    } else if (kind == CELL_PROMISE) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 20, 4);
        if (props == 0u && proto == vm->promise_proto) synth = SYNTH_SHAPE_PROMISE;
    } else if (kind == CELL_TYPED_ARRAY && (meta & (FLAG_TA_AUTO_LEN | FLAG_TA_CUSTOM_PROTO)) == 0u) {
        uint32_t ab_off, props;
        memcpy(&ab_off, o + 8, 4);
        memcpy(&props, o + 32, 4);
        if (ab_off != 0u && props == 0u) {
            const uint8_t *ab = cage + ab_off;
            uint32_t abm, abh;
            memcpy(&abm, ab, 4);
            memcpy(&abh, ab + 16, 4);
            const uint8_t *_ep;
            uint32_t _el;
            if ((abm & 0xffu) == CELL_ARRAY_BUFFER && (abm & FLAG_AB_RESIZABLE) == 0u
                && ept_resolve_buffer_ro(vm, abh, &_ep, &_el)) synth = SYNTH_SHAPE_TYPED_ARRAY;
        }
    } else if (kind == CELL_ARRAY_BUFFER && (meta & FLAG_AB_SHARED) == 0u) {
        uint32_t proto, props;
        memcpy(&proto, o + 12, 4);
        memcpy(&props, o + 24, 4);
        if (props == 0u && proto == vm->array_buffer_proto) synth = SYNTH_SHAPE_ARRAY_BUFFER;
    } else if (kind == CELL_WEAKMAP) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 16, 4);
        if (props == 0u && proto == vm->weakmap_proto) synth = SYNTH_SHAPE_WEAKMAP;
    } else if (kind == CELL_NATIVE_FN || kind == CELL_CLOSURE) {
        uint32_t proto, props;
        memcpy(&proto, o + 8, 4);
        memcpy(&props, o + 16, 4);
        if (props != 0u) {
            if (inline_pic_get_own_props(cage, props, pic, out_val)) return 1;
            if (proto == vm->function_proto) {
                uint32_t psh;
                memcpy(&psh, cage + props + 4, 4);
                if (psh < 0x40000000u) synth = psh | 0x40000000u;
            }
        } else if (proto == vm->function_proto) synth = SYNTH_SHAPE_FUNCTION;
    }
    return synth ? inline_pic_get_synth_cell(vm, cage, o, ohdr, synth, pic, out_val) : 0;
}

int ibex_aot_compact_get_by_id(
    const VmState *vm,
    const uint8_t *cage,
    uint64_t ov,
    uint16_t atom_id,
    const Pic4 *pic,
    uint64_t *out_val
) {
    if (__builtin_expect((ov & PTAG_MASK) == PTAG_OBJECT, 1)) {
        const uint8_t *o = cage + (uint32_t)ov;
        uint64_t hdr;
        memcpy(&hdr, o, 8);
        uint32_t kind = (uint32_t)hdr & 0xffu;
        if (__builtin_expect(kind == CELL_OBJECT, 1)) {
            uint32_t sh = (uint32_t)(hdr >> 32), ic = ((uint32_t)hdr) >> 16;
            return ibex_aot_cold_pic_get_extra(vm, cage, o, sh, ic, atom_id, pic, out_val);
        }
        return ibex_aot_pic_get_synth_cell(vm, cage, o, hdr, pic, out_val);
    } else if ((ov & PTAG_MASK) == PTAG_STRING) {
        return inline_pic_get_proto_synth(vm, cage, SYNTH_SHAPE_STRING, pic, out_val);
    } else if (ov < FIRST_TAG_BITS) {
        return inline_pic_get_proto_synth(vm, cage, SYNTH_SHAPE_NUMBER, pic, out_val);
    }
    return 0;
}

int ibex_aot_try_put_arr_len(
    uint8_t *cage,
    uint8_t *o,
    uint64_t hdr,
    const Pic4 *pic,
    uint64_t val
) {
    uint32_t meta = (uint32_t)hdr;
    if ((meta & (FLAG_FROZEN | FLAG_ARRAY_HAS_INDEX_PROPS)) != 0u || (meta >> 16) > 1u || val >= FIRST_TAG_BITS) return 0;
    uint32_t props;
    memcpy(&props, o + 16, 4);
    if (props != 0u || pic->entries[0].shape_id != SYNTH_SHAPE_ARRAY || (pic->entries[0].kind_epoch & 0xffu) != PIC_ARRAY_LEN_PUT) return 0;
    double nd = u64_to_f64(val);
    uint32_t clen = (uint32_t)(hdr >> 32);
    if (nd < 0.0 || nd > (double)clen || (double)(uint32_t)nd != nd) return 0;
    uint32_t nlen = (uint32_t)nd;
    uint32_t st;
    memcpy(&st, o + 12, 4);
    if (st != 0u) {
        uint8_t *stp = cage + st;
        uint32_t sc, sl;
        memcpy(&sc, stp + 4, 4);
        memcpy(&sl, stp + 8, 4);
        if (sl > sc) return 0;
        if (nlen < sl) {
            if ((meta >> 16) != 0u) {
                if (sl - nlen > 64u) return 0;
                uint32_t emp = SV_EMPTY;
                for (uint32_t _i = nlen; _i < sl; _i++) memcpy(stp + 16 + (size_t)_i * 4u, &emp, 4);
            }
            memcpy(stp + 8, &nlen, 4);
        }
    }
    memcpy(o + 4, &nlen, 4);
    return 1;
}

int ibex_aot_compact_put_by_id(
    VmState *vm,
    uint8_t *cage,
    uint64_t ov,
    uint64_t val,
    uint32_t atom_id,
    const Pic4 *pic
) {
    if (__builtin_expect((ov & PTAG_MASK) != PTAG_OBJECT, 0)) return 0;
    uint32_t off = (uint32_t)ov;
    uint8_t *o = cage + off;
    uint64_t hdr;
    memcpy(&hdr, o, 8);
    uint32_t kind = (uint32_t)hdr & 0xffu;
    if (__builtin_expect(kind != CELL_OBJECT, 0)) {
        return (kind == CELL_ARRAY) ? ibex_aot_try_put_arr_len(cage, o, hdr, pic, val) : 0;
    }
    uint32_t sh = (uint32_t)(hdr >> 32), ic = ((uint32_t)hdr) >> 16;
    return ibex_aot_cold_pic_put_poly(vm, cage, off, sh, ic, atom_id, pic, val);
}

int ibex_aot_compact_get_by_val(
    const VmState *vm,
    const uint8_t *cage,
    uint64_t ov,
    uint64_t kv,
    uint64_t *out_val
) {
    if (__builtin_expect(((ov & PTAG_MASK) == PTAG_OBJECT) & (kv < FIRST_TAG_BITS), 1)) {
        const uint8_t *o = cage + (uint32_t)ov;
        uint32_t m;
        memcpy(&m, o, 4);
        uint32_t k = m & 0xffu;
        double kd = u64_to_f64(kv);
        if (kd >= 0.0 && kd <= 2147483647.0) {
            int32_t si = (int32_t)kd;
            if ((double)si == kd) {
                uint32_t idx = (uint32_t)si, len;
                memcpy(&len, o + 4, 4);
                if (k == CELL_ARRAY && idx < len) {
                    uint32_t st;
                    memcpy(&st, o + 12, 4);
                    uint16_t ek = (uint16_t)(m >> 16);
                    if (st != 0u) {
                        if (ek == 0u) {
                            uint32_t dl;
                            memcpy(&dl, cage + st + 8, 4);
                            if (idx < dl) {
                                double dv;
                                memcpy(&dv, cage + st + 16 + (size_t)idx * 8u, 8);
                                *out_val = f64_to_u64(dv);
                                return 1;
                            }
                        } else {
                            uint32_t sl;
                            memcpy(&sl, cage + st + 8, 4);
                            if (idx < sl) {
                                uint32_t sv;
                                memcpy(&sv, cage + st + 16 + (size_t)idx * 4u, 4);
                                if (sv != SV_EMPTY) {
                                    *out_val = unpack_sv(cage, sv);
                                    return 1;
                                }
                            }
                        }
                    }
                } else if (k == CELL_TYPED_ARRAY && idx < len) {
                    if (inline_ta_get(vm, cage, o, m, idx, out_val)) return 1;
                } else if (k == CELL_OBJECT && (m & FLAG_OBJ_NON_CONFIG) != 0u && idx < 8u) {
                    for (uint32_t _ak = idx + 1u; _ak <= 8u; _ak++) {
                        if (vm->args_shapes[_ak] == len) {
                            if (idx < (m >> 16)) {
                                uint32_t sv;
                                memcpy(&sv, o + 16 + (size_t)idx * 4u, 4);
                                *out_val = unpack_sv(cage, sv);
                                return 1;
                            }
                            break;
                        }
                    }
                }
                if (k == CELL_OBJECT && idx < 0x7fff0000u) {
                    const ByValEntry *be = inline_by_val_lookup_raw_2way(vm->by_val_get, len, 0x80000000u | idx);
                    if (be != NULL) return inline_by_val_get_read(cage, o, m >> 16, be, out_val);
                }
                if (k == CELL_ARRAY && (m & FLAG_ARRAY_HAS_INDEX_PROPS) == 0u && (m >> 16) <= 2u
                    && vm->array_push_clean_epoch == vm->proto_epoch) {
                    uint32_t apr, apo;
                    memcpy(&apr, o + 8, 4);
                    memcpy(&apo, o + 16, 4);
                    if (apr == vm->array_proto && apo == 0u) { *out_val = ETAG_UNDEFINED; return 1; }
                }
            }
        }
        if (ibex_try_get_by_val_int_fast(vm, cage, ov, kv, out_val)) return 1;
    } else if (((ov & PTAG_MASK) == PTAG_STRING) & (kv < UINT64_C(0x41e0000000000000))) {
        double kd = u64_to_f64(kv);
        int32_t si = (int32_t)kd;
        if ((double)si == kd) {
            uint32_t idx = (uint32_t)si;
            const uint8_t *sc = cage + (uint32_t)ov;
            uint32_t sm;
            memcpy(&sm, sc, 4);
            const uint8_t *sd;
            uint32_t sl, sb;
            if (str_raw_view(vm, cage, sc, sm, &sd, &sl, &sb)) {
                if (idx < sl) {
                    uint16_t cu;
                    if ((sm & FLAG_TWO_BYTE) == 0u) cu = sd[idx];
                    else memcpy(&cu, sd + (size_t)idx * 2u, 2);
                    if (cu < 128u) {
                        uint32_t cp = vm->ascii_chars[cu];
                        if (cp != 0u) { *out_val = PTAG_STRING | (uint64_t)cp; return 1; }
                    }
                }
            }
        }
    } else if (((ov & PTAG_MASK) == PTAG_OBJECT) & ((kv & PTAG_MASK) == PTAG_STRING)) {
        const uint8_t *o = cage + (uint32_t)ov;
        uint32_t m;
        memcpy(&m, o, 4);
        if ((m & 0xffu) == CELL_OBJECT) {
            uint32_t sh;
            memcpy(&sh, o + 4, 4);
            uint32_t kp = (uint32_t)kv;
            const ByValEntry *be = inline_by_val_lookup_2way(vm, (uint8_t *)cage, vm->by_val_get, sh, kp);
            if (be != NULL) return inline_by_val_get_read(cage, o, m >> 16, be, out_val);
        } else if ((m & 0xffu) == CELL_ARRAY) {
            uint32_t idx;
            if (parse_ascii_arr_idx(vm, cage, kv, &idx)) {
                uint32_t len;
                memcpy(&len, o + 4, 4);
                if (idx < len) {
                    uint32_t st;
                    memcpy(&st, o + 12, 4);
                    if (st != 0u) {
                        uint32_t sl;
                        memcpy(&sl, cage + st + 8, 4);
                        if (idx < sl) {
                            if ((m >> 16) == 0u) {
                                double dv;
                                memcpy(&dv, cage + st + 16 + (size_t)idx * 8u, 8);
                                *out_val = f64_to_u64(dv);
                                return 1;
                            } else {
                                uint32_t sv;
                                memcpy(&sv, cage + st + 16 + (size_t)idx * 4u, 4);
                                if (sv != SV_EMPTY) { *out_val = unpack_sv(cage, sv); return 1; }
                            }
                        }
                    }
                }
            }
        }
    } else if (((ov & PTAG_MASK) == PTAG_OBJECT) & ((kv & ETAG_MASK) == ETAG_SYMBOL)) {
        uint32_t sym_id = (uint32_t)kv;
        if (sym_id < 0x7fffffffu) {
            const uint8_t *o = cage + (uint32_t)ov;
            uint64_t hdr;
            memcpy(&hdr, o, 8);
            uint32_t m = (uint32_t)hdr, k = m & 0xffu, mk = sym_id | 0x80000000u;
            if (k == CELL_OBJECT) {
                uint32_t sh = (uint32_t)(hdr >> 32);
                if (__builtin_expect(sh == vm->iter_obj_shape && sh != 0u, 0)) {
                    uint32_t ipr;
                    memcpy(&ipr, o + 12, 4);
                    return (ipr != 0u && ipr < 0x40000000u)
                        && ibex_aot_try_mega_get_key(vm, cage, NULL, 0x80000000u | ipr, 0u, mk, out_val) == 1;
                }
                return ibex_aot_try_mega_get_key(vm, cage, o, sh, m >> 16, mk, out_val) == 1;
            } else if (k == CELL_ARRAY) {
                uint32_t pr, po;
                memcpy(&pr, o + 8, 4);
                memcpy(&po, o + 16, 4);
                if (po == 0u && pr == vm->array_proto)
                    return ibex_aot_try_mega_get_key(vm, cage, NULL, SYNTH_SHAPE_ARRAY, 0u, mk, out_val) == 1;
            } else if (k == CELL_MAP) {
                uint32_t pr, po;
                memcpy(&pr, o + 8, 4);
                memcpy(&po, o + 16, 4);
                if (po == 0u && pr != 0u) {
                    uint32_t s = (pr == vm->map_proto) ? SYNTH_SHAPE_MAP : (pr < 0x3fffff00u ? (0xc0000000u | pr) : 0u);
                    if (s != 0u) return ibex_aot_try_mega_get_key(vm, cage, NULL, s, 0u, mk, out_val) == 1;
                }
            } else if (k == CELL_SET) {
                uint32_t pr, po;
                memcpy(&pr, o + 8, 4);
                memcpy(&po, o + 16, 4);
                if (po == 0u && pr != 0u) {
                    uint32_t s = (pr == vm->set_proto) ? SYNTH_SHAPE_SET : (pr < 0x3fffff00u ? (0xc0000001u | pr) : 0u);
                    if (s != 0u) return ibex_aot_try_mega_get_key(vm, cage, NULL, s, 0u, mk, out_val) == 1;
                }
            }
        }
    }
    return 0;
}

int ibex_aot_compact_put_by_val(
    VmState *vm,
    uint8_t *cage,
    uint64_t ov,
    uint64_t kv,
    uint64_t vv
) {
    if (__builtin_expect(((ov & PTAG_MASK) == PTAG_OBJECT) & (kv < FIRST_TAG_BITS), 1)) {
        uint8_t *o = cage + (uint32_t)ov;
        uint32_t m;
        memcpy(&m, o, 4);
        uint32_t k = m & 0xffu;
        double kd = u64_to_f64(kv);
        if (kd >= 0.0 && kd <= 2147483647.0) {
            int32_t si = (int32_t)kd;
            if ((double)si == kd) {
                uint32_t idx = (uint32_t)si, len;
                memcpy(&len, o + 4, 4);
                if (k == CELL_ARRAY && idx < len && (m & (FLAG_FROZEN | FLAG_ARRAY_HAS_INDEX_PROPS)) == 0u) {
                    uint32_t st;
                    memcpy(&st, o + 12, 4);
                    uint16_t ek = (uint16_t)(m >> 16);
                    if (st != 0u) {
                        if (ek == 0u && vv < FIRST_TAG_BITS) {
                            uint32_t dl;
                            memcpy(&dl, cage + st + 8, 4);
                            if (idx < dl) {
                                double dv = u64_to_f64(vv);
                                memcpy(cage + st + 16 + (size_t)idx * 8u, &dv, 8);
                                return 1;
                            }
                        } else if (ek == 1u || ek == 2u) {
                            if (inline_arr_sv_put_fast(vm, cage, o, ek, st, idx, vv)) return 1;
                        }
                    }
                } else if (k == CELL_ARRAY && idx == len && (m & (FLAG_FROZEN | FLAG_ARRAY_HAS_INDEX_PROPS)) == 0u) {
                    if (ibex_try_put_arr_append(vm, cage, (uint32_t)ov, o, m, len, vv)) return 1;
                } else if (k == CELL_TYPED_ARRAY && idx < len) {
                    if (inline_ta_put(vm, cage, o, m, idx, vv)) return 1;
                } else if (k == CELL_OBJECT && idx < 0x7fff0000u) {
                    const ByValEntry *be = inline_by_val_lookup_raw_2way(vm->by_val_put, len, 0x80000000u | idx);
                    if (be != NULL && inline_by_val_put_apply(vm, cage, (uint32_t)ov, o, m, be, vv)) return 1;
                }
            }
        }
        if (ibex_try_put_by_val_int_fast(vm, cage, ov, kv, vv)) return 1;
    } else if (((ov & PTAG_MASK) == PTAG_OBJECT) & ((kv & PTAG_MASK) == PTAG_STRING)) {
        uint32_t off = (uint32_t)ov;
        uint8_t *o = cage + off;
        uint32_t m;
        memcpy(&m, o, 4);
        if ((m & (0xffu | FLAG_FROZEN)) == CELL_OBJECT) {
            uint32_t sh;
            memcpy(&sh, o + 4, 4);
            uint32_t kp = (uint32_t)kv;
            const ByValEntry *be = inline_by_val_lookup_2way(vm, cage, vm->by_val_put, sh, kp);
            if (be != NULL && inline_by_val_put_apply(vm, cage, off, o, m, be, vv)) return 1;
        } else if ((m & 0xffu) == CELL_ARRAY && (m & (FLAG_FROZEN | FLAG_ARRAY_HAS_INDEX_PROPS)) == 0u) {
            uint32_t idx;
            if (parse_ascii_arr_idx(vm, cage, kv, &idx)) {
                uint32_t len;
                memcpy(&len, o + 4, 4);
                if (idx < len) {
                    uint32_t st;
                    memcpy(&st, o + 12, 4);
                    if (st != 0u) {
                        uint16_t ek = (uint16_t)(m >> 16);
                        if (ek == 0u && vv < FIRST_TAG_BITS) {
                            uint32_t dl;
                            memcpy(&dl, cage + st + 8, 4);
                            if (idx < dl) {
                                double dv = u64_to_f64(vv);
                                memcpy(cage + st + 16 + (size_t)idx * 8u, &dv, 8);
                                return 1;
                            }
                        } else if (ek == 1u || ek == 2u) {
                            if (inline_arr_sv_put_fast(vm, cage, o, ek, st, idx, vv)) return 1;
                        }
                    }
                }
            }
        }
    } else if (((ov & PTAG_MASK) == PTAG_OBJECT) & ((kv & ETAG_MASK) == ETAG_SYMBOL)) {
        uint32_t sym_id = (uint32_t)kv;
        if (sym_id < 0x7fffffffu) {
            uint32_t off = (uint32_t)ov;
            uint8_t *o = cage + off;
            uint64_t hdr;
            memcpy(&hdr, o, 8);
            uint32_t m = (uint32_t)hdr;
            if ((m & 0xffu) == CELL_OBJECT
                && inline_mega_put_key(vm, cage, off, o, m, (uint32_t)(hdr >> 32), sym_id | 0x80000000u, vv)) {
                return 1;
            }
        }
    }
    return 0;
}

IBEX_ALWAYS_INLINE int32_t aot_compact_call_finish(
    VmState *vm,
    CallFrame *fp,
    uint64_t cv,
    uint64_t tv,
    uint64_t a0,
    uint64_t a1,
    const uint64_t *args,
    uint64_t site,
    int reg_args,
    uint64_t *out_ret
) {
    uint8_t *cage = vm->cage_base;
    FuncExecMeta *fm = &vm->funcs[fp->fn_id];
    uint32_t pc = AOT_SITE_PC(site), argc = AOT_SITE_X(site);
    vm->fp = fp;
    vm->cur_ip = fm->code + pc;
    if (__builtin_expect((cv & PTAG_MASK) == PTAG_OBJECT, 1)) {
        uint8_t *cl = cage + (uint32_t)cv;
        uint64_t cw0;
        memcpy(&cw0, cl, 8);
        uint32_t kind = (uint32_t)cw0 & 0xffu;
        if (__builtin_expect(kind == CELL_CLOSURE, 1)) {
            uint32_t cl_mod;
            memcpy(&cl_mod, cl + 20, 4);
            if (__builtin_expect(cl_mod == vm->cur_module_id, 1)) {
                uint32_t cfid = (uint32_t)(cw0 >> 32);
                if (__builtin_expect(cfid < vm->num_funcs, 1)) {
                    FuncExecMeta *cfm = &vm->funcs[cfid];
                    if (__builtin_expect((cfm->flags & FUNC_FLAG_CLASS_CTOR) == 0u, 1)) {
                        if (__builtin_expect(cfm->code == NULL, 0)) {
                            if (!ibex_slow_verify_fn(vm, cfid)) return vm->status;
                            cfm = &vm->funcs[cfid];
                        }
                        CallFrame *nxt = fp + 1;
                        uint64_t *nr = fp->regs + fp->num_regs;
                        uint16_t nregs = cfm->num_regs;
                        uint16_t fregs = argc > (uint32_t)nregs ? (uint16_t)argc : nregs;
                        if (__builtin_expect(nxt >= vm->frames_end
                            || (size_t)(vm->reg_stack_end - nr) < (size_t)fregs
                            || vm->aot_depth >= IBEX_AOT_MAX_DEPTH, 0)) {
                            (void)ibex_slow_stack_overflow(vm);
                            return DISPATCH_THROW;
                        }
                        if (reg_args) {
                            if (argc >= 1u) nr[0] = a0;
                            if (argc >= 2u) nr[1] = a1;
                        } else {
                            for (uint32_t i = 0; i < argc; i++) nr[i] = args[i];
                        }
                        aot_fill_undef_fast(nr, argc, nregs);
                        nxt->saved_ip = fm->code + pc + AOT_SITE_LEN(site);
                        nxt->saved_regs = fp->regs;
                        nxt->saved_ics = fm->ics;
                        nxt->regs = nr;
                        nxt->closure = cv;
                        nxt->this_val = tv;
                        uint64_t fmeta = (uint64_t)cfid | ((uint64_t)fregs << 32) | (AOT_SITE_DST(site) << 8) | ((uint64_t)AOT_SITE_LEN(site) << 56);
                        memcpy(&nxt->fn_id, &fmeta, 8);
                        nxt->argc = argc;
                        nxt->mod_id = vm->cur_module_id;
                        uint32_t budget = vm->fuel_budget_left;
                        if (__builtin_expect(--budget == 0u, 0)) {
                            vm->fp = nxt;
                            vm->cur_ip = cfm->code;
                            budget = ibex_slow_budget(vm);
                            if (__builtin_expect(budget == 0u, 0)) {
                                vm->paused_regs = nr;
                                vm->paused_ics = cfm->ics;
                                vm->fuel_budget_left = 0u;
                                return DISPATCH_BUDGET;
                            }
                        }
                        vm->fp = nxt;
                        vm->fuel_budget_left = budget;
                        int32_t cst;
                        if (__builtin_expect(cfm->aot_fn != NULL, 1)) {
                            vm->aot_depth++;
                            cst = cfm->aot_fn(vm, nxt, out_ret);
                            vm->aot_depth--;
                        } else {
                            cst = ibex_aot_dispatch_interpreted(vm, nxt, cfid, out_ret);
                        }
                        if (__builtin_expect(cst != DISPATCH_BUDGET, 1)) vm->fp = fp;
                        return cst;
                    }
                }
            }
        } else if (kind == CELL_NATIVE_FN && argc <= 4u) {
            uint64_t ab[2] = { a0, a1 };
            const uint64_t *ap = reg_args ? (argc ? ab : NULL) : args;
            uint32_t nbid = (uint32_t)(cw0 >> 32);
            if (nbid == BID_INVOKE_HOST_CAP) {
                if (ibex_try_call_cap_fast(vm, cl, cw0, ap, argc, out_ret)) return DISPATCH_OK;
            } else if ((nbid >= BID_DATAVIEW_GET_INT8 && nbid <= BID_DATAVIEW_GET_FLOAT64) || (nbid >= BID_DATAVIEW_SET_INT8 && nbid <= BID_DATAVIEW_SET_FLOAT64)) {
                if (ibex_try_call_dataview_fast(vm, cage, nbid, tv, ap, argc, out_ret)) return DISPATCH_OK;
            } else if (nbid != BID_INVOKE_EXTERNAL_NATIVE && argc <= 3u) {
                if (ibex_try_call_native_fast(vm, cage, nbid, tv, ap, argc, out_ret)) return DISPATCH_OK;
            }
        }
    }
    uint64_t ab[2] = { a0, a1 };
    const uint64_t *ap = reg_args ? (argc ? ab : NULL) : args;
    *out_ret = ibex_aot_call_native_or_hof(vm, cv, tv, ap, argc);
    return vm->status;
}

int32_t ibex_aot_compact_call_noleaf(
    VmState *vm,
    CallFrame *fp,
    uint64_t cv,
    uint64_t tv,
    const uint64_t *args,
    uint64_t site,
    uint64_t *out_ret
) {
    return aot_compact_call_finish(vm, fp, cv, tv, ETAG_UNDEFINED, ETAG_UNDEFINED, args, site, 0, out_ret);
}

int32_t ibex_aot_compact_call_reg_noleaf(
    VmState *vm,
    CallFrame *fp,
    uint64_t cv,
    uint64_t tv,
    uint64_t a0,
    uint64_t a1,
    uint64_t site,
    uint64_t *out_ret
) {
    if (__builtin_expect(AOT_SITE_X(site) > 2u, 0)) __builtin_trap();
    return aot_compact_call_finish(vm, fp, cv, tv, a0, a1, NULL, site, 1, out_ret);
}

int32_t ibex_aot_compact_get_id_slow(
    VmState *vm,
    CallFrame *fp,
    uint64_t ov,
    Pic4 *pic,
    int gk,
    uint64_t site,
    uint64_t *io_cr
) {
    if (gk == 2) {
        return ibex_aot_compact_call_noleaf(vm, fp, *io_cr, ov, NULL, site & UINT64_C(0xffffffffffff), io_cr);
    }
    vm->fp = fp;
    vm->cur_ip = vm->funcs[fp->fn_id].code + AOT_SITE_PC(site);
    *io_cr = ibex_slow_get_by_id(vm, ov, AOT_SITE_X(site), pic);
    return vm->status;
}

int32_t ibex_aot_compact_construct(
    VmState *vm,
    CallFrame *fp,
    uint64_t cv,
    const uint64_t *args,
    uint64_t site,
    uint64_t *out_ret
) {
    FuncExecMeta *fm = &vm->funcs[fp->fn_id];
    uint32_t pc = AOT_SITE_PC(site), argc = AOT_SITE_X(site);
    vm->fp = fp;
    vm->cur_ip = fm->code + pc;
    uint8_t *cage = vm->cage_base;
    if (__builtin_expect(!vm->gc_stress && (cv & PTAG_MASK) == PTAG_OBJECT, 1)) {
        const uint8_t *cl = cage + (uint32_t)cv;
        uint64_t cw0;
        memcpy(&cw0, cl, 8);
        if (__builtin_expect((uint8_t)cw0 == CELL_CLOSURE, 1)) {
            uint32_t ish, cpr, cmod;
            memcpy(&ish, cl + 12, 4);
            memcpy(&cpr, cl + 16, 4);
            memcpy(&cmod, cl + 20, 4);
            uint32_t cfid = (uint32_t)(cw0 >> 32);
            if (__builtin_expect(ish != 0u && cpr != 0u && cmod == vm->cur_module_id
                && cfid < vm->num_funcs && vm->funcs[cfid].code != NULL
                && (vm->funcs[cfid].flags & FUNC_FLAG_NON_CONSTRUCTOR_MASK) == 0u
                && vm->aot_depth < IBEX_AOT_MAX_DEPTH, 1)) {
                FuncExecMeta *cfm = &vm->funcs[cfid];
                CallFrame *nxt = fp + 1;
                uint64_t *nr = fp->regs + fp->num_regs;
                uint16_t nregs = cfm->num_regs;
                uint16_t fregs = argc > (uint32_t)nregs ? (uint16_t)argc : nregs;
                uint64_t inst_v = ETAG_UNDEFINED;
                if (__builtin_expect(nxt < vm->frames_end && (size_t)(vm->reg_stack_end - nr) >= (size_t)fregs
                    && inline_alloc_ctor_inst(vm, cage, ish, cpr, cfm->ctor_inline_cap, &inst_v), 1)) {
                    for (uint32_t i = 0; i < argc; i++) nr[i] = args[i];
                    aot_fill_undef_fast(nr, argc, nregs);
                    nxt->saved_ip = fm->code + pc + AOT_SITE_LEN(site);
                    nxt->saved_regs = fp->regs;
                    nxt->saved_ics = fm->ics;
                    nxt->regs = nr;
                    nxt->closure = cv;
                    nxt->this_val = inst_v;
                    uint64_t fmeta = (uint64_t)cfid | ((uint64_t)fregs << 32) | (AOT_SITE_DST(site) << 8) | ((uint64_t)AOT_SITE_LEN(site) << 56);
                    memcpy(&nxt->fn_id, &fmeta, 8);
                    nxt->argc = argc;
                    nxt->mod_id = cmod | 0x80000000u;
                    uint32_t budget = vm->fuel_budget_left;
                    if (__builtin_expect(--budget == 0u, 0)) {
                        vm->fp = nxt;
                        vm->cur_ip = cfm->code;
                        budget = ibex_slow_budget(vm);
                        if (__builtin_expect(budget == 0u, 0)) {
                            vm->paused_regs = nr;
                            vm->paused_ics = cfm->ics;
                            vm->fuel_budget_left = 0u;
                            return DISPATCH_BUDGET;
                        }
                    }
                    vm->fp = nxt;
                    vm->fuel_budget_left = budget;
                    int32_t cst;
                    if (__builtin_expect(cfm->aot_fn != NULL, 1)) {
                        vm->aot_depth++;
                        cst = cfm->aot_fn(vm, nxt, out_ret);
                        vm->aot_depth--;
                    } else {
                        cst = ibex_aot_dispatch_interpreted(vm, nxt, cfid, out_ret);
                    }
                    if (__builtin_expect(cst != DISPATCH_BUDGET, 1)) vm->fp = fp;
                    if (__builtin_expect(cst == DISPATCH_OK && ((*out_ret) & PTAG_MASK) != PTAG_OBJECT, 0)) {
                        if (__builtin_expect((cfm->flags & FUNC_FLAG_DERIVED_CTOR) != 0u, 0)) {
                            vm->cur_ip = fm->code + pc;
                            ibex_slow_derived_ctor_bad_ret(vm, *out_ret);
                            return DISPATCH_THROW;
                        }
                        *out_ret = nxt->this_val;
                    }
                    return cst;
                }
            }
        } else if ((uint8_t)cw0 == CELL_NATIVE_FN) {
            uint32_t nbid = (uint32_t)(cw0 >> 32);
            if (argc <= 1u && nbid == BID_ARRAY_CTOR && inline_try_array_ctor_fast(vm, cage, args, argc, out_ret)) return DISPATCH_OK;
            if ((nbid == BID_WEAKMAP_CTOR || nbid == BID_MAP_CTOR || nbid == BID_SET_CTOR) && argc <= 1u
                && ibex_try_construct_coll_fast(vm, cage, nbid, args, argc, out_ret)) return DISPATCH_OK;
            if (argc == 1u && nbid == BID_SET_CTOR
                && ibex_try_new_set_from_array_fast(vm, cage, args[0], out_ret)) return DISPATCH_OK;
        }
    }
    *out_ret = ibex_slow_construct(vm, cv, args, argc);
    return vm->status;
}
