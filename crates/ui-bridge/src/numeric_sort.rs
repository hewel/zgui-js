//! Stable LSD radix sort over native-endian typed-array views.

use js_runtime::helpers::{NumericWords, map_numeric_indices, throw_range_error};
use js_runtime::{JsResult, js::Uint32Array};

use crate::js::{L, S, Value};

// Bound temporary storage (eight rank bytes and four index bytes per row) to 96 MiB.
const MAX_ROWS: usize = 8 * 1024 * 1024;
const ALLOCATION_ERROR: &str = "numeric sort scratch allocation failed";
type Word = [u8; 4];

enum Ranks {
    Narrow(Vec<[u8; 4]>),
    Wide(Vec<[u8; 8]>),
}

pub(super) fn sort<'s>(
    s: &mut S<'s, '_>,
    count: usize,
    keys: Value<'s>,
    descending: bool,
    out: Value<'s>,
) -> JsResult<L<'s, Uint32Array>> {
    if count > MAX_ROWS {
        return Err(throw_range_error(s, "numeric sort exceeds row limit"));
    }
    map_numeric_indices(
        s,
        keys,
        out,
        count,
        |words| {
            let reverse = if descending { u32::MAX } else { 0 };
            match words {
                NumericWords::Int32(words) => integers(words, reverse ^ (1 << 31)),
                NumericWords::Uint32(words) => integers(words, reverse),
                NumericWords::Float64(words) => {
                    let mut ranks = scratch(count)?;
                    ranks.extend(words.iter().map(|&word| {
                        float_rank(f64::from_ne_bytes(word), descending).to_le_bytes()
                    }));
                    Ok(Ranks::Wide(ranks))
                }
            }
        },
        |ranks, out| match ranks {
            Ranks::Narrow(keys) => radix(&keys, out),
            Ranks::Wide(keys) => radix(&keys, out),
        },
    )
}

fn scratch<T>(count: usize) -> Result<Vec<T>, &'static str> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(count)
        .map_err(|_| ALLOCATION_ERROR)?;
    Ok(values)
}

fn integers(words: &[Word], mask: u32) -> Result<Ranks, &'static str> {
    let mut ranks = scratch(words.len())?;
    ranks.extend(
        words
            .iter()
            .map(|&word| (u32::from_ne_bytes(word) ^ mask).to_le_bytes()),
    );
    Ok(Ranks::Narrow(ranks))
}

fn float_rank(value: f64, descending: bool) -> u64 {
    if value.is_nan() {
        return u64::MAX;
    }
    let bits = if value == 0.0 { 0 } else { value.to_bits() };
    let sign = 1 << 63;
    let rank = if bits & sign == 0 { bits ^ sign } else { !bits };
    if descending { !rank } else { rank }
}

fn radix<const N: usize>(keys: &[[u8; N]], out: &mut [Word]) -> Result<(), &'static str> {
    let mut hist = [[0u32; 256]; N];
    for key in keys {
        for (counts, &digit) in hist.iter_mut().zip(key) {
            counts[digit as usize] += 1;
        }
    }
    let count = keys.len() as u32;
    let active = hist.each_ref().map(|h| !h.contains(&count));
    let mut passes = hist.iter_mut().enumerate().filter(|(i, _)| active[*i]);
    let Some((first, offsets)) = passes.next() else {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = (index as u32).to_ne_bytes();
        }
        return Ok(());
    };
    // Choose the first destination by parity so the last scatter lands in JS storage.
    let remaining = active.into_iter().filter(|&used| used).count() - 1;
    let mut tmp = scratch(if remaining == 0 { 0 } else { keys.len() })?;
    if remaining != 0 {
        tmp.resize(keys.len(), [0; 4]);
    }
    let (mut dst, mut src) = (out, tmp.as_mut_slice());
    if !remaining.is_multiple_of(2) {
        std::mem::swap(&mut dst, &mut src);
    }
    prefix(offsets);
    for (index, key) in keys.iter().enumerate() {
        let pos = &mut offsets[key[first] as usize];
        dst[*pos as usize] = (index as u32).to_ne_bytes();
        *pos += 1;
    }
    for (digit, offsets) in passes {
        std::mem::swap(&mut dst, &mut src);
        prefix(offsets);
        for &word in src.iter() {
            let key = &keys[u32::from_ne_bytes(word) as usize];
            let pos = &mut offsets[key[digit] as usize];
            dst[*pos as usize] = word;
            *pos += 1;
        }
    }
    Ok(())
}

fn prefix(hist: &mut [u32; 256]) {
    let mut offset = 0;
    for size in hist {
        let count = *size;
        *size = offset;
        offset += count;
    }
}
