//! Web primitives in every QuickJS context, including compute workers.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use rquickjs::{
    Array, Class, Ctx, Exception, Function, IntoJs, JsLifetime, Object, TypedArray, Value,
    class::Trace, function::Opt,
};
use url::{Url, form_urlencoded, quirks};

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
    unsafe extern "C" {
        fn getrandom(buf: *mut core::ffi::c_void, buflen: usize, flags: u32) -> isize;
    }
    while !dest.is_empty() {
        // SAFETY: `dest` is a valid mutable byte slice of length `dest.len()`.
        let n = unsafe { getrandom(dest.as_mut_ptr().cast(), dest.len(), 0) };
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

enum CryptoSource {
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

#[derive(JsLifetime)]
struct CryptoState {
    source: Rc<RefCell<CryptoSource>>,
}

type AbortTimeoutScheduler =
    dyn for<'js> Fn(&Ctx<'js>, Function<'js>, f64) -> rquickjs::Result<()>;

#[derive(JsLifetime)]
struct AbortTimeoutState {
    scheduler: Rc<RefCell<Option<Box<AbortTimeoutScheduler>>>>,
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct NativeUrl {
    #[qjs(skip_trace)]
    url: Url,
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct NativeTextDecoder {
    fatal: bool,
    ignore_bom: bool,
    seen_bom: bool,
    streaming: bool,
    #[qjs(skip_trace)]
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

pub(super) fn install<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    // Each bootstrap script's completion value is its installer function.
    let initialize: Function<'js> = ctx.eval(include_str!("web_url.js"))?;
    let component = Object::new(ctx.clone())?;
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
        component.set(name, id)?;
    }
    initialize.call::<_, ()>((
        Function::new(ctx.clone(), parse_url)?,
        Function::new(ctx.clone(), can_parse_url)?,
        Function::new(ctx.clone(), get_url)?,
        Function::new(ctx.clone(), set_url)?,
        Function::new(ctx.clone(), parse_params)?,
        Function::new(ctx.clone(), serialize_params)?,
        component,
    ))?;
    let initialize: Function<'js> = ctx.eval(include_str!("web_text.js"))?;
    initialize.call::<_, ()>((
        Function::new(ctx.clone(), encode_utf8)?,
        Function::new(ctx.clone(), create_decoder)?,
        Function::new(ctx.clone(), decode_utf8)?,
    ))?;

    let timeout_scheduler: Rc<RefCell<Option<Box<AbortTimeoutScheduler>>>> =
        Rc::new(RefCell::new(None));
    let _ = ctx.store_userdata(AbortTimeoutState {
        scheduler: Rc::clone(&timeout_scheduler),
    });
    let schedule_abort = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, callback: Function<'js>, ms: f64| -> rquickjs::Result<bool> {
            let borrowed = timeout_scheduler.borrow();
            let Some(scheduler) = borrowed.as_deref() else {
                return Ok(false);
            };
            scheduler(&ctx, callback, ms)?;
            Ok(true)
        },
    )?;
    let initialize: Function<'js> = ctx.eval(include_str!("web_events.js"))?;
    let dom_exception: Value<'js> = initialize.call((schedule_abort,))?;

    let crypto_source = Rc::new(RefCell::new(CryptoSource::OsCsprng));
    let _ = ctx.store_userdata(CryptoState {
        source: Rc::clone(&crypto_source),
    });
    let fill_source = Rc::clone(&crypto_source);
    let fill_fn = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, bytes: TypedArray<'js, u8>| -> rquickjs::Result<()> {
            fill_random_bytes(&ctx, &fill_source, bytes)
        },
    )?;
    let uuid_source = crypto_source;
    let uuid_fn = Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> rquickjs::Result<String> {
        generate_random_uuid(&ctx, &uuid_source)
    })?;
    let initialize: Function<'js> = ctx.eval(include_str!("web_crypto.js"))?;
    initialize.call::<_, ()>((dom_exception, fill_fn, uuid_fn))?;
    Ok(())
}

/// Switches this context's `globalThis.crypto` byte source to a deterministic
/// `splitmix64-v1` stream (used strictly in virtual-time preview and preflight).
pub fn set_deterministic_crypto(ctx: &Ctx<'_>, state: Rc<Cell<u64>>) -> rquickjs::Result<()> {
    let Some(crypto) = ctx.userdata::<CryptoState>() else {
        return Err(Exception::throw_internal(
            ctx,
            "web globals crypto state is not initialized",
        ));
    };
    *crypto.source.borrow_mut() = CryptoSource::Deterministic(state);
    Ok(())
}

#[allow(unsafe_code)]
fn fill_random_bytes<'js>(
    ctx: &Ctx<'js>,
    source: &RefCell<CryptoSource>,
    bytes: TypedArray<'js, u8>,
) -> rquickjs::Result<()> {
    let Some(mut raw) = bytes.as_raw() else {
        return Err(Exception::throw_type(
            ctx,
            "crypto.getRandomValues cannot write to a detached ArrayBuffer",
        ));
    };
    if raw.len() > MAX_RANDOM_BYTES {
        return Err(Exception::throw_range(
            ctx,
            "crypto.getRandomValues byteLength exceeds 65536 bytes",
        ));
    }
    // SAFETY: `web_crypto.js` validates a fixed, non-shared, non-detached `ArrayBuffer`
    // before invoking this helper, and no JS runs while `slice` is borrowed.
    let slice = unsafe { raw.as_mut() };
    source
        .borrow()
        .fill_bytes(slice)
        .map_err(|msg| Exception::throw_internal(ctx, &msg))
}

fn generate_random_uuid(ctx: &Ctx<'_>, source: &RefCell<CryptoSource>) -> rquickjs::Result<String> {
    let mut bytes = [0u8; 16];
    source
        .borrow()
        .fill_bytes(&mut bytes)
        .map_err(|msg| Exception::throw_internal(ctx, &msg))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format_uuid_v4(&bytes))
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

pub fn set_abort_timeout_scheduler<'js>(
    ctx: &Ctx<'js>,
    scheduler: impl for<'a> Fn(&Ctx<'a>, Function<'a>, f64) -> rquickjs::Result<()> + 'static,
) -> rquickjs::Result<()> {
    let Some(state) = ctx.userdata::<AbortTimeoutState>() else {
        return Err(Exception::throw_internal(
            ctx,
            "web globals abort timeout state is not initialized",
        ));
    };
    *state.scheduler.borrow_mut() = Some(Box::new(scheduler));
    Ok(())
}

fn encode_utf8(ctx: Ctx<'_>, input: String) -> rquickjs::Result<TypedArray<'_, u8>> {
    crate::alloc_bytes(&ctx, input.as_bytes())
}

fn create_decoder(
    ctx: Ctx<'_>,
    fatal: bool,
    ignore_bom: bool,
) -> rquickjs::Result<Class<'_, NativeTextDecoder>> {
    Class::instance(ctx, NativeTextDecoder::new(fatal, ignore_bom))
}

#[allow(unsafe_code)]
fn decode_utf8<'js>(
    ctx: Ctx<'js>,
    decoder: Class<'js, NativeTextDecoder>,
    bytes: TypedArray<'js, u8>,
    stream: bool,
) -> rquickjs::Result<rquickjs::String<'js>> {
    let decoded = {
        // SAFETY: No JavaScript or QuickJS API is invoked while `slice` borrows `bytes`,
        // and `web_text.js` rejects resizable/growable backing buffers prior to entry.
        let slice = unsafe { bytes.as_bytes() }.unwrap_or(&[]);
        decoder.borrow_mut().decode_chunk(slice, stream)
    };
    match decoded {
        Ok(text) => crate::alloc_string(&ctx, &text),
        Err(()) => Err(Exception::throw_type(&ctx, "Invalid UTF-8 data")),
    }
}

fn parse(input: &str, base: Option<&str>) -> Option<Url> {
    let base = match base {
        Some(base) => Some(Url::parse(base).ok()?),
        None => None,
    };
    Url::options().base_url(base.as_ref()).parse(input).ok()
}

fn can_parse_url(input: String, base: Opt<String>) -> bool {
    parse(&input, base.0.as_deref()).is_some()
}

fn parse_url<'js>(
    ctx: Ctx<'js>,
    input: String,
    base: Opt<String>,
) -> rquickjs::Result<Option<Class<'js, NativeUrl>>> {
    parse(&input, base.0.as_deref())
        .map(|url| Class::instance(ctx, NativeUrl { url }))
        .transpose()
}

fn get_url<'js>(
    ctx: Ctx<'js>,
    url: Class<'js, NativeUrl>,
    key: u8,
) -> rquickjs::Result<Value<'js>> {
    let url = &url.borrow().url;
    let value = match key {
        HREF => quirks::href(url),
        ORIGIN => return quirks::origin(url).into_js(&ctx),
        PROTOCOL => quirks::protocol(url),
        USERNAME => quirks::username(url),
        PASSWORD => quirks::password(url),
        HOST => quirks::host(url),
        HOSTNAME => quirks::hostname(url),
        PORT => quirks::port(url),
        PATHNAME => quirks::pathname(url),
        SEARCH => quirks::search(url),
        HASH => quirks::hash(url),
        _ => return Err(Exception::throw_internal(&ctx, "unknown URL component")),
    };
    value.into_js(&ctx)
}

fn set_url<'js>(
    ctx: Ctx<'js>,
    url: Class<'js, NativeUrl>,
    key: u8,
    value: String,
) -> rquickjs::Result<()> {
    let url = &mut url.borrow_mut().url;
    let _ = match key {
        HREF => {
            return quirks::set_href(url, &value)
                .map_err(|_| Exception::throw_type(&ctx, "Invalid URL"));
        }
        PROTOCOL => quirks::set_protocol(url, &value),
        USERNAME => quirks::set_username(url, &value),
        PASSWORD => quirks::set_password(url, &value),
        HOST => quirks::set_host(url, &value),
        HOSTNAME => quirks::set_hostname(url, &value),
        PORT => quirks::set_port(url, &value),
        PATHNAME => {
            quirks::set_pathname(url, &value);
            return Ok(());
        }
        SEARCH => {
            quirks::set_search(url, &value);
            return Ok(());
        }
        HASH => {
            quirks::set_hash(url, &value);
            return Ok(());
        }
        _ => {
            return Err(Exception::throw_internal(
                &ctx,
                "unknown writable URL component",
            ));
        }
    };
    Ok(())
}

fn parse_params(ctx: Ctx<'_>, query: String) -> rquickjs::Result<Array<'_>> {
    let pairs = Array::new(ctx.clone())?;
    for (i, (key, value)) in form_urlencoded::parse(query.as_bytes()).enumerate() {
        let pair = Array::new(ctx.clone())?;
        pair.set(0, key.as_ref())?;
        pair.set(1, value.as_ref())?;
        pairs.set(i, pair)?;
    }
    Ok(pairs)
}

fn serialize_params(pairs: Array<'_>) -> rquickjs::Result<String> {
    let len: u32 = pairs.as_object().get("length")?;
    if len > MAX_PARAM_PAIRS {
        return Err(Exception::throw_range(
            pairs.ctx(),
            "too many URLSearchParams pairs",
        ));
    }
    let mut query = form_urlencoded::Serializer::new(String::new());
    for index in 0..len as usize {
        let pair: Array = pairs.get(index)?;
        let key: String = pair.get(0)?;
        let value: String = pair.get(1)?;
        query.append_pair(&key, &value);
    }
    Ok(query.finish())
}
