//! Application time reads the native platform clock; execution budgets never do.
use std::{cell::Cell,rc::Rc,sync::Arc};
use js_runtime::{JsResult, PendingException, new_closure, v8, v8_helpers::alloc_string};
use serde_json::{Value,json};
use zgui::platform::Clock;

const WORKER_CRYPTO_STREAM_TAG: u64 = 0x776f_726b_5f63_7279;

pub(crate) fn derive_worker_crypto_seed(base_seed: u32, worker_index: u64) -> u64 {
    let mut mixed = (u64::from(base_seed) ^ WORKER_CRYPTO_STREAM_TAG)
        .wrapping_add(worker_index.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    js_runtime::splitmix64_next(&mut mixed)
}

pub(crate) struct Environment {
    clock:Arc<dyn Clock>,
    epoch_ms:Option<u64>,
    seed:u32,
    random:Cell<u64>,
    crypto_random:Rc<Cell<u64>>,
    worker_crypto_counter:Cell<u64>,
}
impl Environment {
    pub(crate) fn new(clock:Arc<dyn Clock>,epoch_ms:Option<u64>,seed:u32)->Rc<Self> {
        Rc::new(Self{
            clock,
            epoch_ms,
            seed,
            random:Cell::new(u64::from(seed)),
            crypto_random:Rc::new(Cell::new(u64::from(seed) ^ js_runtime::CRYPTO_STREAM_TAG)),
            worker_crypto_counter:Cell::new(0),
        })
    }
    pub(crate) fn now_us(&self)->u64 { self.clock.timestamp().since_origin().as_micros() as u64 }
    pub(crate) fn is_virtual(&self)->bool { self.epoch_ms.is_some() }
    #[cfg(feature = "ibex")]
    pub(crate) fn ibex_env(&self) -> ibex_vm::HostEnv {
        use ibex_vm::{HostClock, HostCryptoRng, HostEnv, HostRng};
        use std::sync::Mutex;
        fn rng(seed: u64) -> HostRng {
            let state = Mutex::new(seed);
            HostRng::from_next_u64(move || {
                js_runtime::splitmix64_next(&mut state.lock().expect("Ibex preview RNG"))
            })
        }
        let seed = u64::from(self.seed);
        let mut env = HostEnv { rng: Some(rng(seed)), ..HostEnv::default() };
        if let Some(epoch) = self.epoch_ms {
            let clock = Arc::clone(&self.clock);
            env.time_origin_ms = Some(epoch as f64);
            env.clock = HostClock::Callback(Arc::new(move || {
                (epoch + clock.timestamp().since_origin().as_millis() as u64) as i64
            }));
            env.crypto_rng = HostCryptoRng::Custom(rng(seed ^ js_runtime::CRYPTO_STREAM_TAG));
        }
        env
    }
    pub(crate) fn virtual_now_ms(&self)->u64 { self.epoch_ms.unwrap_or(0) + self.now_us() / 1000 }
    pub(crate) fn next_seed(&self)->u64 {
        let state = self.random.get().wrapping_add(0x9e3779b97f4a7c15);
        self.random.set(state);
        state
    }
    pub(crate) fn next_worker_crypto_seed(&self)->u64 {
        let index = self.worker_crypto_counter.get().wrapping_add(1);
        self.worker_crypto_counter.set(index);
        derive_worker_crypto_seed(self.seed, index)
    }
    pub(crate) fn configuration(epoch_ms:Option<u64>,seed:u32)->Value {
        json!({"revision":"native-clock-date-v1","mode":if epoch_ms.is_some(){"virtual"}else{"wall"},
            "epochMs":epoch_ms,"timeZone":"UTC","date":if epoch_ms.is_some(){"virtual-utc"}else{"ambient-real"},
            "performanceNow":"native-elapsed-ms","random":{"algorithm":"splitmix64-v1","seed":seed}})
    }
    pub(crate) fn crypto_configuration(epoch_ms:Option<u64>,seed:u32)->Value {
        if epoch_ms.is_some() {
            json!({"source":"splitmix64-v1","seed":seed})
        } else {
            json!({"source":"os-csprng"})
        }
    }
    pub(crate) fn install(self: &Rc<Self>, s: &mut v8::PinScope<'_, '_>) -> JsResult<()> {
        let elapsed = Rc::clone(self);
        let performance = new_closure(s, move |_, _, mut rv| {
            rv.set_double(elapsed.clock.timestamp().since_origin().as_secs_f64() * 1000.0);
        })?;
        let wall = Rc::clone(self);
        // Date uses integer milliseconds; performance retains submillisecond precision.
        let date = new_closure(s, move |_, _, mut rv| {
            rv.set_double(wall.virtual_now_ms() as f64);
        })?;
        let rng = Rc::clone(self);
        let random = new_closure(s, move |_, _, mut rv| {
            rv.set_double(rng.next_random());
        })?;
        let source = alloc_string(s, INSTALL)?;
        let script = v8::Script::compile(s, source, None).ok_or(PendingException)?;
        let install = v8::Local::<v8::Function>::try_from(script.run(s).ok_or(PendingException)?)
            .expect("environment bootstrap evaluates to a function");
        let receiver = v8::undefined(s);
        let virtual_clock = v8::Boolean::new(s, self.is_virtual());
        install
            .call(s, receiver.into(), &[virtual_clock.into(), date.into(), performance.into(), random.into()])
            .ok_or(PendingException)?;
        if self.is_virtual() {
            js_runtime::set_deterministic_crypto(s, Rc::clone(&self.crypto_random))?;
        }
        Ok(())
    }
    fn next_random(&self)->f64 {
        let state=self.random.get().wrapping_add(0x9e3779b97f4a7c15);
        self.random.set(state);
        let mut value=state;
        value=(value^(value>>30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value=(value^(value>>27)).wrapping_mul(0x94d049bb133111eb);
        value^=value>>31;
        (value>>11) as f64*(1.0/9007199254740992.0)
    }
}

const INSTALL:&str=r#"((virtual, now, monotonic, random) => {
    globalThis.performance = Object.freeze({ now: monotonic });
    Object.defineProperty(Math, 'random', { value: random, writable: true, configurable: true });
    if (!virtual) return;
    const NativeDate = globalThis.Date;
    function Date(...args) {
        if (new.target) return Reflect.construct(NativeDate, args.length ? args : [now()], new.target);
        return new NativeDate(now()).toString();
    }
    Object.defineProperties(Date, {
        parse: { value: NativeDate.parse, writable: true, configurable: true },
        UTC: { value: NativeDate.UTC, writable: true, configurable: true }
    });
    Date.prototype = NativeDate.prototype;
    Object.defineProperty(Date, 'length', { value: 7, configurable: true });
    Object.defineProperty(Date, 'now', { value: now, writable: true, configurable: true });
    Object.defineProperty(Date.prototype, 'constructor', { value: Date, writable: true, configurable: true });
    globalThis.Date = Date;
})"#;

#[cfg(test)]
mod tests {
    use super::*;
    use js_runtime::{DiagnosticKind, JsRuntime, RuntimeLimits};
    use std::time::Duration;
    use zgui::platform::VirtualClock;

    fn runtime(clock: Arc<VirtualClock>, epoch_ms: Option<u64>, seed: u32) -> JsRuntime {
        let env = Environment::new(clock, epoch_ms, seed);
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        engine.with_context(|s| env.install(s)).unwrap();
        engine
    }

    #[test]
    fn virtual_clock_date_random_and_frozen_clock_interrupt_work() {
        let clock = Arc::new(VirtualClock::new());
        clock.advance(Duration::from_micros(1250));
        let mut engine = runtime(clock.clone(), Some(1_700_000_000_000), 7);
        engine.evaluate_script(r#"
            if (Date.now() !== 1700000000001 || new Date().getTime() !== Date.now()) throw Error('clock');
            if (performance.now() !== 1.25 || Date() !== new Date().toString()) throw Error('date/perf');
            if (Date.UTC(2000, 0, 1) !== 946684800000 || new Date(123).getTime() !== 123) throw Error('static');
            class ChildDate extends Date {}
            if (!(new ChildDate() instanceof ChildDate)) throw Error('subclass');
            globalThis.original = Date.now();
            'ok';
        "#).unwrap();
        clock.advance(Duration::from_micros(9750));
        engine.evaluate_script("if (Date.now() !== original + 10 || performance.now() !== 11) throw Error('advance'); 'ok';").unwrap();

        // Infinite JS is interrupted by wall deadline while virtual clock stays frozen.
        let before = clock.timestamp().since_origin();
        let err = engine.evaluate_script("for(;;){}").unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::Interrupted);
        assert_eq!(clock.timestamp().since_origin(), before);
    }

    #[test]
    fn crypto_routes_by_clock_mode_and_stays_independent_of_math_random() {
        let sample = |epoch_ms, call_crypto: bool| -> (String, String) {
            let mut eng = runtime(Arc::new(VirtualClock::new()), epoch_ms, 42);
            let uuid = if call_crypto {
                eng.evaluate_script("crypto.randomUUID()").unwrap()
            } else {
                String::new()
            };
            let math = eng.evaluate_script("JSON.stringify([Math.random(), Math.random()])").unwrap();
            (uuid, math)
        };
        let (_, base_math) = sample(Some(1_700_000_000_000), false);
        let (v1, v1_math) = sample(Some(1_700_000_000_000), true);
        let (v2, _) = sample(Some(1_700_000_000_000), true);
        assert_eq!(v1, v2, "virtual clock crypto must replay deterministically");
        assert_eq!(v1_math, base_math, "crypto must not perturb Math.random()");

        let env_a = Environment::new(Arc::new(VirtualClock::new()), Some(1_700_000_000_000), 42);
        let env_b = Environment::new(Arc::new(VirtualClock::new()), Some(1_700_000_000_000), 42);
        let (wa1, wa2) = (env_a.next_worker_crypto_seed(), env_a.next_worker_crypto_seed());
        assert_eq!((wa1, wa2), (env_b.next_worker_crypto_seed(), env_b.next_worker_crypto_seed()));
        assert_ne!(wa1, wa2);

        // Wall-clock mode (epoch_ms: None) routes crypto to OS CSPRNG even with identical seed.
        let (w1, _) = sample(None, true);
        let (w2, _) = sample(None, true);
        assert_ne!(w1, w2, "wall-clock mode must draw OS CSPRNG");
    }
}
