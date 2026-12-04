//! Web primitives in every V8 context, including compute workers.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    rc::Rc,
};

use crate::{
    Brand, new_branded, read_brand,
    v8_helpers::{
        JsResult, PendingException, alloc_bytes, alloc_string, eval, fixed_buffer, new_closure,
        set_prop, string_value, throw_error, throw_range_error, throw_type_error, with_uint8_array,
    },
};
use url::{Url, form_urlencoded, quirks};
use v8::{
    Array, ArrayBufferView, Function, FunctionCallbackArguments, Local, Object, PinScope,
    Uint8Array, Value,
};

/// Domain separation tag XORed with the run seed for deterministic virtual-time `crypto`.
pub const CRYPTO_STREAM_TAG: u64 = 0x6372_7970_746f_5f76;

const MAX_RANDOM_BYTES: usize = 65_536;

/// Advances a `splitmix64-v1` state and returns the next 64-bit output word.
pub fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Fills `dest` sequentially with little-endian 64-bit words from `splitmix64-v1`,
/// discarding unused trailing bytes of the final word per call.
pub fn fill_splitmix64_bytes(state: &mut u64, dest: &mut [u8]) {
    for chunk in dest.chunks_mut(8) {
        let word = splitmix64_next(state).to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn fill_os_random(mut dest: &mut [u8]) -> Result<(), String> {
    while !dest.is_empty() {
        // SAFETY: `dest` is a valid mutable byte slice of length `dest.len()`.
        let n = unsafe { libc::getrandom(dest.as_mut_ptr().cast(), dest.len(), 0) };
        if n > 0 {
            let written = usize::try_from(n).unwrap_or(0);
            if written == 0 || written > dest.len() {
                return Err("OS CSPRNG returned invalid byte count".into());
            }
            dest = &mut dest[written..];
        } else if n == 0 {
            return Err("OS CSPRNG returned unexpected EOF".into());
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("OS CSPRNG unavailable: {err}"));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn fill_os_random(_dest: &mut [u8]) -> Result<(), String> {
    Err("OS CSPRNG is unsupported on this platform".into())
}

#[derive(Default)]
enum CryptoSource {
    #[default]
    OsCsprng,
    Deterministic(Rc<Cell<u64>>),
}

impl CryptoSource {
    fn fill_bytes(&self, dest: &mut [u8]) -> Result<(), String> {
        match self {
            Self::OsCsprng => fill_os_random(dest),
            Self::Deterministic(cell) => {
                let mut state = cell.get();
                fill_splitmix64_bytes(&mut state, dest);
                cell.set(state);
                Ok(())
            }
        }
    }
}

type AbortTimeoutScheduler =
    dyn for<'s, 'i> Fn(&mut PinScope<'s, 'i>, Local<'s, Function>, f64) -> JsResult<()>;

#[derive(Default)]
pub(crate) struct WebGlobalsSlot {
    source: CryptoSource,
    scheduler: Option<Rc<AbortTimeoutScheduler>>,
}

struct NativeUrl {
    url: Url,
    revision: u64,
}

impl NativeUrl {
    fn commit_query(&mut self, url: Url) -> u64 {
        self.url = url;
        // Keep every revision exactly representable as a JavaScript number.
        self.revision = (self.revision + 1) & ((1 << 53) - 1);
        self.revision
    }
}

struct NativeTextDecoder {
    fatal: bool,
    ignore_bom: bool,
    seen_bom: bool,
    streaming: bool,
    pending: [u8; 3],
    pending_len: u8,
}

impl NativeTextDecoder {
    fn new(fatal: bool, ignore_bom: bool) -> Self {
        Self {
            fatal,
            ignore_bom,
            seen_bom: false,
            streaming: false,
            pending: [0; 3],
            pending_len: 0,
        }
    }

    fn push_segment(&mut self, out: &mut String, segment: &str) {
        if segment.is_empty() {
            return;
        }
        if !self.seen_bom {
            self.seen_bom = true;
            if !self.ignore_bom
                && let Some(stripped) = segment.strip_prefix('\u{feff}')
            {
                out.push_str(stripped);
                return;
            }
        }
        out.push_str(segment);
    }

    fn decode_chunk(&mut self, mut rest: &[u8], stream: bool) -> Result<String, ()> {
        if !self.streaming {
            self.pending_len = 0;
            self.seen_bom = false;
        }
        self.streaming = stream;

        let mut out = String::with_capacity(rest.len());

        while self.pending_len > 0 && !rest.is_empty() {
            let old_len = self.pending_len as usize;
            let mut buf = [0u8; 4];
            buf[..old_len].copy_from_slice(&self.pending[..old_len]);
            buf[old_len] = rest[0];
            match std::str::from_utf8(&buf[..old_len + 1]) {
                Ok(valid) => {
                    self.pending_len = 0;
                    rest = &rest[1..];
                    self.push_segment(&mut out, valid);
                }
                Err(err) => match err.error_len() {
                    None => {
                        self.pending[old_len] = rest[0];
                        self.pending_len += 1;
                        rest = &rest[1..];
                    }
                    Some(bad_len) => {
                        if self.fatal {
                            self.streaming = false;
                            self.pending_len = 0;
                            return Err(());
                        }
                        self.push_segment(&mut out, "\u{fffd}");
                        if bad_len <= old_len {
                            let remain = old_len - bad_len;
                            self.pending.copy_within(bad_len..old_len, 0);
                            self.pending_len = remain as u8;
                        } else {
                            self.pending_len = 0;
                            rest = &rest[1..];
                        }
                    }
                },
            }
        }

        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    self.push_segment(&mut out, valid);
                    rest = &[];
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let (valid, after) = rest.split_at(valid_len);
                        if let Ok(valid_str) = std::str::from_utf8(valid) {
                            self.push_segment(&mut out, valid_str);
                        }
                        rest = after;
                    }
                    match err.error_len() {
                        Some(bad_len) => {
                            if self.fatal {
                                self.streaming = false;
                                self.pending_len = 0;
                                return Err(());
                            }
                            self.push_segment(&mut out, "\u{fffd}");
                            rest = &rest[bad_len..];
                        }
                        None => {
                            if stream {
                                let rem = rest.len();
                                self.pending[..rem].copy_from_slice(rest);
                                self.pending_len = rem as u8;
                            } else if self.fatal {
                                self.streaming = false;
                                self.pending_len = 0;
                                return Err(());
                            } else {
                                self.push_segment(&mut out, "\u{fffd}");
                            }
                            rest = &[];
                        }
                    }
                }
            }
        }

        if !stream && self.pending_len > 0 {
            self.pending_len = 0;
            if self.fatal {
                self.streaming = false;
                return Err(());
            }
            self.push_segment(&mut out, "\u{fffd}");
        }

        Ok(out)
    }
}

const HREF: u8 = 0;
const ORIGIN: u8 = 1;
const PROTOCOL: u8 = 2;
const USERNAME: u8 = 3;
const PASSWORD: u8 = 4;
const HOST: u8 = 5;
const HOSTNAME: u8 = 6;
const PORT: u8 = 7;
const PATHNAME: u8 = 8;
const SEARCH: u8 = 9;
const HASH: u8 = 10;
const MAX_PARAM_PAIRS: u32 = 65_536;

pub(crate) fn install(s: &mut PinScope<'_, '_>) -> JsResult<()> {
    let component = Object::new(s);
    for (name, id) in [
        ("href", HREF),
        ("origin", ORIGIN),
        ("protocol", PROTOCOL),
        ("username", USERNAME),
        ("password", PASSWORD),
        ("host", HOST),
        ("hostname", HOSTNAME),
        ("port", PORT),
        ("pathname", PATHNAME),
        ("search", SEARCH),
        ("hash", HASH),
    ] {
        let id = v8::Integer::new(s, i32::from(id));
        set_prop(s, component, name, id.into())?;
    }
    let parse_url_fn = binding(s, |s, args| parse_url(s, args, false))?;
    let can_parse_url = binding(s, |s, args| parse_url(s, args, true))?;
    let get_url = binding(s, get_url)?;
    let set_url = binding(s, set_url)?;
    let url_revision = binding(s, url_revision)?;
    let url_query_pairs = binding(s, url_query_pairs)?;
    let parse_params = binding(s, parse_params)?;
    let serialize_params = binding(s, serialize_params)?;
    let max_pairs = v8::Integer::new_from_unsigned(s, MAX_PARAM_PAIRS);
    installer(
        s,
        include_str!("web_url.js"),
        &[
            parse_url_fn.into(),
            can_parse_url.into(),
            get_url.into(),
            set_url.into(),
            url_revision.into(),
            url_query_pairs.into(),
            parse_params.into(),
            serialize_params.into(),
            component.into(),
            max_pairs.into(),
        ],
    )?;

    let encode = binding(s, |s, args| {
        let text = string_value(s, args.get(0))?;
        Ok(alloc_bytes(s, text.as_bytes())?.into())
    })?;
    let decoder = binding(s, |s, args| {
        let decoder = NativeTextDecoder::new(args.get(0).is_true(), args.get(1).is_true());
        Ok(new_branded(s, Brand::TextDecoder, RefCell::new(decoder))?.into())
    })?;
    let decode = binding(s, decode_utf8)?;
    installer(
        s,
        include_str!("web_text.js"),
        &[encode.into(), decoder.into(), decode.into()],
    )?;

    let schedule = binding(s, |s, args| {
        let scheduler = s
            .get_slot::<WebGlobalsSlot>()
            .and_then(|state| state.scheduler.clone());
        let scheduled = if let Some(scheduler) = scheduler {
            let callback = Local::<Function>::try_from(args.get(0))
                .map_err(|_| throw_type_error(s, "expected an abort callback"))?;
            let ms = args.get(1).number_value(s).ok_or(PendingException)?;
            scheduler(s, callback, ms)?;
            true
        } else {
            false
        };
        Ok(v8::Boolean::new(s, scheduled).into())
    })?;
    let dom_exception = installer(s, include_str!("web_events.js"), &[schedule.into()])?;

    let fill = binding(s, fill_random_bytes)?;
    let uuid = binding(s, |s, _| generate_random_uuid(s))?;
    installer(
        s,
        include_str!("web_crypto.js"),
        &[dom_exception, fill.into(), uuid.into()],
    )?;
    Ok(())
}

pub(crate) fn installer<'s>(
    s: &mut PinScope<'s, '_>,
    text: &str,
    arguments: &[Local<'s, Value>],
) -> JsResult<Local<'s, Value>> {
    let f = Local::<Function>::try_from(eval(s, text)?)
        .map_err(|_| throw_error(s, "web installer is not a function"))?;
    let receiver = v8::undefined(s);
    f.call(s, receiver.into(), arguments)
        .ok_or(PendingException)
}

pub(crate) fn binding<'s>(
    s: &mut PinScope<'s, '_>,
    f: impl for<'a, 'i> Fn(
        &mut PinScope<'a, 'i>,
        FunctionCallbackArguments<'a>,
    ) -> JsResult<Local<'a, Value>>
    + 'static,
) -> JsResult<Local<'s, Function>> {
    new_closure(s, move |s, args, mut rv| {
        if let Ok(value) = f(s, args) {
            rv.set(value);
        }
    })
}

/// Switches this context's `globalThis.crypto` byte source to a deterministic
/// `splitmix64-v1` stream (used strictly in virtual-time preview and preflight).
pub fn set_deterministic_crypto(s: &mut PinScope<'_, '_>, state: Rc<Cell<u64>>) -> JsResult<()> {
    let Some(web) = s.get_slot_mut::<WebGlobalsSlot>() else {
        return Err(throw_error(s, "web globals are not initialized"));
    };
    web.source = CryptoSource::Deterministic(state);
    Ok(())
}

fn fill_random_bytes<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let view = Local::<ArrayBufferView>::try_from(args.get(0))
        .map_err(|_| throw_type_error(s, "expected a TypedArray view"))?;
    let len = view.byte_length();
    if len > MAX_RANDOM_BYTES {
        return Err(throw_range_error(
            s,
            "crypto.getRandomValues byteLength exceeds 65536 bytes",
        ));
    }
    let buffer = view.buffer(s).ok_or(PendingException)?;
    if buffer.is_immutable() {
        return Err(throw_type_error(
            s,
            "crypto.getRandomValues cannot write to an immutable ArrayBuffer",
        ));
    }
    let store = fixed_buffer(s, buffer, "crypto.getRandomValues")?;
    let start = view.byte_offset();
    let source = &s
        .get_slot::<WebGlobalsSlot>()
        .expect("web globals installed")
        .source;
    // Chunk lengths are multiples of the PRNG word size except for the last piece.
    let mut scratch = [0; 1024];
    let result = store[start..start + len]
        .chunks(scratch.len())
        .try_for_each(|cells| {
            let random = &mut scratch[..cells.len()];
            source.fill_bytes(random)?;
            for (cell, &byte) in cells.iter().zip(random.iter()) {
                cell.set(byte);
            }
            Ok(())
        });
    result.map_err(|msg: String| throw_error(s, &msg))?;
    Ok(v8::undefined(s).into())
}

fn generate_random_uuid<'s>(s: &mut PinScope<'s, '_>) -> JsResult<Local<'s, Value>> {
    let mut bytes = [0u8; 16];
    s.get_slot::<WebGlobalsSlot>()
        .expect("web globals installed")
        .source
        .fill_bytes(&mut bytes)
        .map_err(|msg| throw_error(s, &msg))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(alloc_string(s, &format_uuid_v4(&bytes))?.into())
}

fn format_uuid_v4(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 36];
    let mut pos = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out[pos] = b'-';
            pos += 1;
        }
        out[pos] = HEX[(byte >> 4) as usize];
        out[pos + 1] = HEX[(byte & 0x0f) as usize];
        pos += 2;
    }
    String::from_utf8(out.to_vec()).expect("hex ASCII UUID is valid UTF-8")
}

/// Install the host timer integration used by `AbortSignal.timeout`.
pub fn set_abort_timeout_scheduler(
    s: &mut PinScope<'_, '_>,
    scheduler: impl for<'a, 'i> Fn(&mut PinScope<'a, 'i>, Local<'a, Function>, f64) -> JsResult<()>
    + 'static,
) -> JsResult<()> {
    let Some(web) = s.get_slot_mut::<WebGlobalsSlot>() else {
        return Err(throw_error(s, "web globals are not initialized"));
    };
    web.scheduler = Some(Rc::new(scheduler));
    Ok(())
}

fn decode_utf8<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let decoder = read_brand::<RefCell<NativeTextDecoder>>(s, args.get(0), Brand::TextDecoder)?;
    let view = Local::<Uint8Array>::try_from(args.get(1))
        .map_err(|_| throw_type_error(s, "expected a Uint8Array"))?;
    let stream = args.get(2).is_true();
    let decoded = if view.has_buffer()
        && let Some(store) = view.get_backing_store()
        && store.is_shared()
    {
        if store.is_resizable_by_user_javascript() {
            return Err(throw_type_error(s, "Expected a fixed-length buffer"));
        }
        // V8's CopyContents uses atomic reads for shared storage. Never borrow
        // shared backing memory as a Rust slice while another agent can mutate it.
        let mut bytes = vec![0; view.byte_length()];
        if view.copy_contents(&mut bytes) != bytes.len() {
            return Err(throw_type_error(s, "could not read TextDecoder input"));
        }
        decoder.borrow_mut().decode_chunk(&bytes, stream)
    } else {
        with_uint8_array(s, view, usize::MAX, "TextDecoder input", |bytes| {
            Ok(decoder.borrow_mut().decode_chunk(bytes, stream))
        })?
    };
    let text = decoded.map_err(|()| throw_type_error(s, "Invalid UTF-8 data"))?;
    Ok(alloc_string(s, &text)?.into())
}

fn parse(input: &str, base: Option<&str>) -> Option<Url> {
    let base = match base {
        Some(base) => Some(Url::parse(base).ok()?),
        None => None,
    };
    Url::options().base_url(base.as_ref()).parse(input).ok()
}

fn parse_url<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
    test: bool,
) -> JsResult<Local<'s, Value>> {
    let input = string_value(s, args.get(0))?;
    let base = if args.length() > 1 {
        Some(string_value(s, args.get(1))?)
    } else {
        None
    };
    let parsed = parse(&input, base.as_deref());
    if test {
        Ok(v8::Boolean::new(s, parsed.is_some()).into())
    } else if let Some(url) = parsed {
        let native = NativeUrl { url, revision: 0 };
        Ok(new_branded(s, Brand::Url, RefCell::new(native))?.into())
    } else {
        Ok(v8::null(s).into())
    }
}

fn get_url<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let native = read_brand::<RefCell<NativeUrl>>(s, args.get(0), Brand::Url)?;
    let key = args.get(1).uint32_value(s).ok_or(PendingException)? as u8;
    let url = &native.borrow().url;
    let value = match key {
        HREF => quirks::href(url),
        ORIGIN => return Ok(alloc_string(s, &quirks::origin(url))?.into()),
        PROTOCOL => quirks::protocol(url),
        USERNAME => quirks::username(url),
        PASSWORD => quirks::password(url),
        HOST => quirks::host(url),
        HOSTNAME => quirks::hostname(url),
        PORT => quirks::port(url),
        PATHNAME => quirks::pathname(url),
        SEARCH => quirks::search(url),
        HASH => quirks::hash(url),
        _ => return Err(throw_error(s, "unknown URL component")),
    };
    Ok(alloc_string(s, value)?.into())
}

fn set_url<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let native = read_brand::<RefCell<NativeUrl>>(s, args.get(0), Brand::Url)?;
    let key = args.get(1).uint32_value(s).ok_or(PendingException)? as u8;
    let value = string_value(s, args.get(2))?;
    if matches!(key, HREF | SEARCH) {
        let candidate = if key == HREF {
            Url::parse(&value).map_err(|_| throw_type_error(s, "Invalid URL"))?
        } else {
            let mut candidate = native.borrow().url.clone();
            quirks::set_search(&mut candidate, &value);
            candidate
        };
        if candidate
            .query_pairs()
            .nth(MAX_PARAM_PAIRS as usize)
            .is_some()
        {
            return Err(too_many_params(s));
        }
        let revision = native.borrow_mut().commit_query(candidate);
        return Ok(v8::Number::new(s, revision as f64).into());
    }
    let url = &mut native.borrow_mut().url;
    let _ = match key {
        PROTOCOL => quirks::set_protocol(url, &value),
        USERNAME => quirks::set_username(url, &value),
        PASSWORD => quirks::set_password(url, &value),
        HOST => quirks::set_host(url, &value),
        HOSTNAME => quirks::set_hostname(url, &value),
        PORT => quirks::set_port(url, &value),
        PATHNAME => {
            quirks::set_pathname(url, &value);
            Ok(())
        }
        HASH => {
            quirks::set_hash(url, &value);
            Ok(())
        }
        _ => return Err(throw_error(s, "unknown writable URL component")),
    };
    Ok(v8::undefined(s).into())
}

fn url_revision<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let native = read_brand::<RefCell<NativeUrl>>(s, args.get(0), Brand::Url)?;
    let revision = native.borrow().revision;
    Ok(v8::Number::new(s, revision as f64).into())
}

fn url_query_pairs<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let native = read_brand::<RefCell<NativeUrl>>(s, args.get(0), Brand::Url)?;
    query_pairs_array(s, native.borrow().url.query_pairs())
}

fn parse_params<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let query = string_value(s, args.get(0))?;
    query_pairs_array(s, form_urlencoded::parse(query.as_bytes()))
}

fn too_many_params(s: &mut PinScope<'_, '_>) -> PendingException {
    throw_range_error(s, "too many URLSearchParams pairs")
}

fn query_pairs_array<'s, 'query>(
    s: &mut PinScope<'s, '_>,
    query: impl Iterator<Item = (Cow<'query, str>, Cow<'query, str>)>,
) -> JsResult<Local<'s, Value>> {
    let pairs = Array::new(s, 0);
    for (index, (key, value)) in query.enumerate() {
        if index >= MAX_PARAM_PAIRS as usize {
            return Err(too_many_params(s));
        }
        v8::scope!(let s, s);
        let key = alloc_string(s, &key)?;
        let value = alloc_string(s, &value)?;
        let pair = Array::new_with_elements(s, &[key.into(), value.into()]);
        let index = alloc_string(s, &index.to_string())?;
        if pairs.create_data_property(s, index.into(), pair.into()) != Some(true) {
            return Err(PendingException);
        }
    }
    Ok(pairs.into())
}

fn serialize_params<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let pairs = Local::<Array>::try_from(args.get(0))
        .map_err(|_| throw_type_error(s, "expected URLSearchParams pairs"))?;
    let len = pairs.length();
    let extra = args.get(1);
    let count = len.saturating_add(u32::from(!extra.is_undefined()));
    if count > MAX_PARAM_PAIRS {
        return Err(too_many_params(s));
    }
    let mut query = form_urlencoded::Serializer::new(String::new());
    for index in 0..count {
        v8::scope!(let s, s);
        let pair = if index == len {
            extra
        } else {
            pairs.get_index(s, index).ok_or(PendingException)?
        };
        let pair = Local::<Array>::try_from(pair)
            .map_err(|_| throw_type_error(s, "expected a URLSearchParams pair"))?;
        let key = pair.get_index(s, 0).ok_or(PendingException)?;
        let value = pair.get_index(s, 1).ok_or(PendingException)?;
        query.append_pair(&string_value(s, key)?, &string_value(s, value)?);
    }
    Ok(alloc_string(s, &query.finish())?.into())
}
