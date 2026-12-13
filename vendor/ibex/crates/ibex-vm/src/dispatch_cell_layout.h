/*
 * Self-contained cell layout field offsets, C-referenced `BuiltinId` constants, and
 * `__CPROVER__`-aware kernel-only `IBEX_ASSERT` macro shared between `ibex-vm` C units,
 * `dispatch_abi.h`, `dispatch_fast_inline.h`, and `ibex-aot`.
 *
 * Every `OFF_*` and `BID_*` constant here is compile-time `_Static_assert`-locked against
 * Rust `core::mem::offset_of!(ibex_heap::*Cell, ...)` and `ibex_vm::builtins::BuiltinId`
 * in `crates/ibex-vm/tests/c_abi_parity.rs`.
 *
 * @ref LLP 0028.000#21-new-self-contained-dispatch_cell_layouth--compile-time-lockstep-c_abi_parityrs — cell layout & BuiltinId C lockstep
 * @ref LLP 0028.000#22-__cprover__-aware-ibex_assert-for-kernel-owned-state-only-dispatch_cell_layouth — kernel-only IBEX_ASSERT
 */

#ifndef IBEX_DISPATCH_CELL_LAYOUT_H
#define IBEX_DISPATCH_CELL_LAYOUT_H

#include <stddef.h>
#include <stdint.h>

/*
 * Kernel-only invariant assertion macro:
 * - Active under CBMC (`__CPROVER__`) and debug / `IBEX_C_ASSERTS=1` builds (`IBEX_DEBUG_ASSERTS`).
 * - Compiles to `((void)0)` in release builds (zero perf / binary-size cost).
 * - MUST ONLY assert kernel-owned invariants (`vm`, `cage`, `out_res`, `nursery_ptr`, `frames`).
 *   NEVER assert guest-corruptible cage fields under `T1b`; those always fail closed via `return 0`.
 */
#if defined(__CPROVER__)
#  include <assert.h>
#  define IBEX_ASSERT(cond) assert(cond)
#elif defined(IBEX_DEBUG_ASSERTS)
#  include <stdlib.h>
#  define IBEX_ASSERT(cond) do { if (__builtin_expect(!(cond), 0)) abort(); } while (0)
#else
#  define IBEX_ASSERT(cond) ((void)0)
#endif

#if defined(__clang__) || (defined(__GNUC__) && __GNUC__ >= 7)
#  define IBEX_FALLTHROUGH __attribute__((fallthrough))
#else
#  define IBEX_FALLTHROUGH ((void)0)
#endif

/* ============================================================================
 * GC Cell Field Byte Offsets (lockstep with `crates/ibex-heap/src/cell.rs`)
 * ============================================================================ */

/* CellKind (exact lockstep with crates/ibex-heap/src/cell.rs) */
#define CELL_BOXED_DOUBLE   1u
#define CELL_OBJECT         2u
#define CELL_SV_ARRAY       3u
#define CELL_DOUBLE_ARRAY   4u
#define CELL_ARRAY          5u
#define CELL_STRING_INLINE  6u
#define CELL_STRING_EXT     7u
#define CELL_CLOSURE        8u
#define CELL_UPVAL_CELL     9u
#define CELL_NATIVE_FN      10u
#define CELL_ARRAY_BUFFER   11u
#define CELL_TYPED_ARRAY    12u
#define CELL_PROMISE        15u
#define CELL_MAP            16u
#define CELL_SET            17u
#define CELL_WEAKMAP        18u
#define CELL_REGEXP         20u
#define CELL_PROXY          21u
#define CELL_STRING_SLICE   23u
#define FLAG_FROZEN         (1u << 9)
#define FLAG_OBJ_NON_CONFIG (1u << 11)
#define FLAG_EXTERNAL       (1u << 11)
#define FLAG_HOST_ARENA     (1u << 12)
#define FLAG_DATAVIEW       (1u << 12)
#define FLAG_NON_EXTENSIBLE (1u << 13)
#define FLAG_ARRAY_HAS_INDEX_PROPS (1u << 13)
#define FLAG_AB_RESIZABLE   (1u << 13)
#define FLAG_AB_SHARED      (1u << 15)
#define FLAG_TA_CUSTOM_PROTO (1u << 13)
#define FLAG_TA_AUTO_LEN    (1u << 15)
#define FLAG_TWO_BYTE       (1u << 10)
#define FLAG_IMMUTABLE_PROTO (1u << 10)
#define FLAG_COW            (1u << 13)
#define FLAG_REMEMBERED     (1u << 14)

/* CellHeader (8 bytes at offset 0 of every cell) */
#define OFF_HDR_META                0u
#define OFF_HDR_EXTRA               4u

/* BoxedDoubleCell (16 bytes) */
#define OFF_BD_VALUE                8u
#define SIZE_BOXED_DOUBLE_CELL      16u

/* ObjectCell (16 bytes + inline slots) */
#define OFF_OBJ_OVERFLOW            8u
#define OFF_OBJ_PROTO               12u
#define OFF_OBJ_SLOTS               16u

/* SmallValueArrayCell & DoubleArrayCell (16 bytes + elements) */
#define OFF_SVA_LEN                 8u
#define OFF_SVA_PAD                 12u
#define OFF_SVA_SLOTS               16u
#define OFF_DA_LEN                  8u
#define OFF_DA_PAD                  12u
#define OFF_DA_ELEMS                16u

/* ArrayCell (24 bytes) */
#define OFF_ARR_PROTO               8u
#define OFF_ARR_STORAGE             12u
#define OFF_ARR_PROPS               16u
#define OFF_ARR_SHAPE_ID            20u
#define SIZE_ARRAY_CELL             24u

/* StringInlineCell (16 bytes + bytes) */
#define OFF_STR_INLINE_HASH         8u
#define OFF_STR_INLINE_BYTE_LEN     12u
#define OFF_STR_INLINE_DATA         16u

/* StringExternalCell (32 bytes) */
#define OFF_STR_EXT_HASH            8u
#define OFF_STR_EXT_EXT_ID          12u
#define OFF_STR_EXT_EPT             16u
#define OFF_STR_EXT_BYTE_LEN        24u
#define SIZE_STRING_EXT_CELL        32u

/* StringSliceCell (24 bytes) */
#define OFF_STR_SLICE_HASH          8u
#define OFF_STR_SLICE_BYTE_OFF      12u
#define OFF_STR_SLICE_BYTE_LEN      16u
#define OFF_STR_SLICE_PARENT        20u
#define SIZE_STRING_SLICE_CELL      24u

/* ClosureCell (24 bytes + upvals) */
#define OFF_CL_PROTO                8u
#define OFF_CL_INSTANCE_SHAPE       12u
#define OFF_CL_PROPS                16u
#define OFF_CL_MOD_ID               20u
#define OFF_CL_UPVALS               24u

/* UpvalCell (16 bytes) */
#define OFF_UPVAL_VALUE             8u
#define SIZE_UPVAL_CELL             16u

/* NativeFnCell (24 bytes) */
#define OFF_NF_PROTO                8u
#define OFF_NF_BOUND_CAP            12u
#define OFF_NF_PROPS                16u
#define OFF_NF_NAME_STR             20u
#define SIZE_NATIVE_FN_CELL         24u

/* ArrayBufferCell (32 bytes) */
#define OFF_AB_EXT_ID               8u
#define OFF_AB_PROTO                12u
#define OFF_AB_EPT                  16u
#define OFF_AB_PROPS                24u
#define OFF_AB_PAD                  28u
#define SIZE_ARRAY_BUFFER_CELL      32u

/* TypedArrayCell (40 bytes) */
#define OFF_TA_BUFFER               8u
#define OFF_TA_BYTE_OFFSET          12u
#define OFF_TA_BYTE_LEN             16u
#define OFF_TA_PROTO                20u
#define OFF_TA_EPT                  24u
#define OFF_TA_PROPS                32u
#define SIZE_TYPED_ARRAY_CELL       40u

/* BigIntCell (24 bytes) */
#define OFF_BI_INLINE_I64           8u
#define OFF_BI_EPT                  16u
#define SIZE_BIGINT_CELL            24u

/* PromiseCell (24 bytes) */
#define OFF_PR_PROTO                8u
#define OFF_PR_RESULT               12u
#define OFF_PR_REACTIONS            16u
#define OFF_PR_PROPS                20u
#define SIZE_PROMISE_CELL           24u

/* CollectionCell (32 bytes: Map / Set / WeakMap / WeakSet) */
#define OFF_COLL_PROTO              8u
#define OFF_COLL_ENTRIES            12u
#define OFF_COLL_PROPS              16u
#define OFF_COLL_CLEAR_EPOCH        20u
#define OFF_COLL_HT                 24u
#define OFF_COLL_PAD                28u
#define SIZE_COLLECTION_CELL        32u

/* RegExpCell (32 bytes) */
#define OFF_RE_PROTO                8u
#define OFF_RE_SOURCE               12u
#define OFF_RE_FLAGS                16u
#define OFF_RE_LAST_INDEX           20u
#define OFF_RE_PROPS                24u
#define SIZE_REGEXP_CELL            32u

/* ProxyCell (16 bytes) */
#define OFF_PX_TARGET               8u
#define OFF_PX_HANDLER              12u
#define SIZE_PROXY_CELL             16u

/* WeakRefCell (24 bytes) */
#define OFF_WR_PROTO                8u
#define OFF_WR_TARGET               12u
#define OFF_WR_PROPS                16u
#define SIZE_WEAKREF_CELL           24u

/* ============================================================================
 * C-Referenced BuiltinId Constants (lockstep with `src/builtin_ids.rs`)
 * ============================================================================ */

#define BID_PARSE_INT               3u
#define BID_PARSE_FLOAT             4u
#define BID_GLOBAL_IS_NAN           5u
#define BID_GLOBAL_IS_FINITE        6u
#define BID_INVOKE_HOST_CAP         7u
#define BID_OBJECT_CTOR             10u
#define BID_OBJECT_KEYS             11u
#define BID_OBJECT_VALUES           12u
#define BID_OBJECT_ASSIGN           14u
#define BID_OBJECT_CREATE           15u
#define BID_OBJECT_FREEZE           16u
#define BID_OBJECT_IS_FROZEN        17u
#define BID_OBJECT_GET_PROTO        18u
#define BID_OBJECT_HAS_OWN          19u
#define BID_OBJECT_PROTO_HAS_OWN    20u
#define BID_OBJECT_PROTO_TO_STRING  21u
#define BID_ARRAY_CTOR              30u
#define BID_ARRAY_IS_ARRAY          31u
#define BID_ARRAY_PUSH              33u
#define BID_ARRAY_POP               34u
#define BID_ARRAY_SLICE             35u
#define BID_ARRAY_JOIN              36u
#define BID_ARRAY_INDEX_OF          37u
#define BID_ARRAY_INCLUDES          38u
#define BID_ARRAY_MAP               39u
#define BID_ARRAY_FILTER            40u
#define BID_ARRAY_REDUCE            41u
#define BID_ARRAY_FOR_EACH          42u
#define BID_ARRAY_SOME              43u
#define BID_ARRAY_EVERY             44u
#define BID_ARRAY_FIND              45u
#define BID_ARRAY_CONCAT            46u
#define BID_ARRAY_FILL              48u
#define BID_ARRAY_SHIFT             49u
#define BID_ARRAY_SORT              50u
#define BID_STRING_CTOR             60u
#define BID_STRING_FROM_CHAR_CODE   61u
#define BID_STRING_SLICE            62u
#define BID_STRING_SUBSTRING        63u
#define BID_STRING_INDEX_OF         64u
#define BID_STRING_INCLUDES         65u
#define BID_STRING_STARTS_WITH      66u
#define BID_STRING_ENDS_WITH        67u
#define BID_STRING_SPLIT            68u
#define BID_STRING_TRIM             69u
#define BID_STRING_TO_LOWER         70u
#define BID_STRING_CHAR_AT          72u
#define BID_STRING_CHAR_CODE_AT     73u
#define BID_STRING_REPEAT           74u
#define BID_STRING_REPLACE          75u
#define BID_NUMBER_CTOR             80u
#define BID_NUMBER_IS_NAN           81u
#define BID_NUMBER_IS_FINITE        82u
#define BID_NUMBER_IS_INTEGER       83u
#define BID_NUMBER_TO_FIXED         84u
#define BID_NUMBER_TO_STRING        85u
#define BID_MATH_ABS                90u
#define BID_MATH_FLOOR              91u
#define BID_MATH_CEIL               92u
#define BID_MATH_ROUND              93u
#define BID_MATH_TRUNC              94u
#define BID_MATH_MIN                95u
#define BID_MATH_MAX                96u
#define BID_MATH_SQRT               97u
#define BID_MATH_POW                98u
#define BID_MATH_SIN                99u
#define BID_MATH_COS                100u
#define BID_MATH_LOG                101u
#define BID_MATH_EXP                102u
#define BID_MATH_IMUL               103u
#define BID_MATH_CLZ32              104u
#define BID_MATH_RANDOM             105u
#define BID_FUNCTION_CALL           131u
#define BID_FUNCTION_APPLY          132u
#define BID_TYPED_ARRAY_FILL        154u
#define BID_TYPED_ARRAY_SUBARRAY    155u
#define BID_TYPED_ARRAY_SET         156u
#define BID_BOUND_CALLBACK          160u
#define BID_RETURN_THIS             161u
#define BID_REGEXP_CTOR             170u
#define BID_REGEXP_EXEC             171u
#define BID_REGEXP_TEST             172u
#define BID_STRING_MATCH            174u
#define BID_STRING_SEARCH           176u
#define BID_PROMISE_RESOLVE         191u
#define BID_MAP_CTOR                210u
#define BID_MAP_GET                 211u
#define BID_MAP_SET                 212u
#define BID_MAP_HAS                 213u
#define BID_MAP_DELETE              214u
#define BID_MAP_KEYS                217u
#define BID_MAP_VALUES              218u
#define BID_MAP_ENTRIES             219u
#define BID_SET_CTOR                220u
#define BID_SET_ADD                 221u
#define BID_SET_HAS                 222u
#define BID_SET_DELETE              223u
#define BID_SET_VALUES              226u
#define BID_WEAKMAP_CTOR            230u
#define BID_WEAKMAP_GET             231u
#define BID_WEAKMAP_SET             232u
#define BID_WEAKMAP_HAS             233u
#define BID_REFLECT_GET             250u
#define BID_REFLECT_APPLY           254u
#define BID_OBJECT_IS               260u
#define BID_ARRAY_AT                279u
#define BID_ARRAY_VALUES            283u
#define BID_STRING_LAST_INDEX_OF    290u
#define BID_STRING_TRIM_START       293u
#define BID_DECODE_URI_COMPONENT    323u
#define BID_ARRAY_BUFFER_IS_VIEW    331u
#define BID_STRING_LOCALE_COMPARE   382u
#define BID_PRIVATE_BRAND_GET       402u
#define BID_OBJECT_REST             407u
#define BID_IS_FAST_ARRAY           408u
#define BID_ITERATOR_NEXT           409u
#define BID_REGEXP_LIT_TEST         410u
#define BID_ARRAY_APPEND_ITERABLE   411u
#define BID_CALL_SUPER              412u
#define BID_CALL_SUPER_SPREAD       413u
#define BID_CALL_SUPER_FORWARD      415u
#define BID_DATAVIEW_GET_INT8       424u
#define BID_DATAVIEW_GET_UINT8      425u
#define BID_DATAVIEW_GET_INT16      426u
#define BID_DATAVIEW_GET_UINT16     427u
#define BID_DATAVIEW_GET_INT32      428u
#define BID_DATAVIEW_GET_UINT32     429u
#define BID_DATAVIEW_GET_FLOAT32    430u
#define BID_DATAVIEW_GET_FLOAT64    431u
#define BID_DATAVIEW_SET_INT8       434u
#define BID_DATAVIEW_SET_UINT8      435u
#define BID_DATAVIEW_SET_INT16      436u
#define BID_DATAVIEW_SET_UINT16     437u
#define BID_DATAVIEW_SET_INT32      438u
#define BID_DATAVIEW_SET_UINT32     439u
#define BID_DATAVIEW_SET_FLOAT32    440u
#define BID_DATAVIEW_SET_FLOAT64    441u
#define BID_NUMBER_IS_SAFE_INTEGER  453u
#define BID_INVOKE_EXTERNAL_NATIVE  459u
#define BID_STRING_VALUE_OF         499u
#define BID_TAG_ARGUMENTS_OBJ       502u
#define BID_SET_GENERATOR_PROTO     503u
#define BID_TO_PROPERTY_KEY         549u
#define BID_BIGINT_STEP             550u
#define BID_FOR_IN_KEYS             568u
#define BID_STRING_SUBSTR           569u
#define BID_CREATE_DATA_PROPERTY    571u
#define BID_AWAIT_PROMISE_THEN      572u
#define BID_COPY_DATA_PROPERTIES    574u

#endif /* IBEX_DISPATCH_CELL_LAYOUT_H */
