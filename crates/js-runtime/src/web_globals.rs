//! Web primitives in every QuickJS context, including compute workers.

use rquickjs::{
    Array, Class, Ctx, Exception, Function, IntoJs, JsLifetime, Object, TypedArray, Value,
    class::Trace, function::Opt,
};
use url::{Url, form_urlencoded, quirks};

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
    initialize.call((
        Function::new(ctx.clone(), encode_utf8)?,
        Function::new(ctx.clone(), create_decoder)?,
        Function::new(ctx.clone(), decode_utf8)?,
    ))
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
