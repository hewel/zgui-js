//! Application time reads the native platform clock; execution budgets never do.
use std::{cell::Cell,rc::Rc,sync::Arc};
use rquickjs::{Ctx,Function};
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
    pub(crate) fn install(self:&Rc<Self>,ctx:&Ctx<'_>)->rquickjs::Result<()> {
        let elapsed=self.clone();
        let performance=Function::new(ctx.clone(),move ||elapsed.clock.timestamp().since_origin().as_secs_f64()*1000.0)?;
        let wall=self.clone();
        // Date has integer millisecond precision; performance retains the submillisecond part.
        let date=Function::new(ctx.clone(),move ||(wall.epoch_ms.unwrap_or(0)+wall.now_us()/1000) as f64)?;
        let random=self.clone();
        let random=Function::new(ctx.clone(),move ||random.next_random())?;
        let install:Function=ctx.eval(INSTALL)?;
        install.call::<_, ()>((self.is_virtual(),date,performance,random))?;
        if self.is_virtual() {
            js_runtime::set_deterministic_crypto(ctx, Rc::clone(&self.crypto_random))?;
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
    use std::time::Duration;
    use js_runtime::{JsRuntime,DiagnosticKind,RuntimeLimits};
    use zgui::platform::VirtualClock;

    fn runtime(clock:Arc<VirtualClock>,seed:u32)->JsRuntime {
        let environment=Environment::new(clock,Some(1_700_000_000_000),seed);
        let mut engine=JsRuntime::new(RuntimeLimits::default()).unwrap();
        engine.with_context(|ctx|environment.install(&ctx)).unwrap();
        engine
    }
    #[test]
    fn date_construction_call_and_static_apis_share_native_time() {
        let clock=Arc::new(VirtualClock::new());
        clock.advance(Duration::from_micros(1250));
        let mut engine=runtime(clock.clone(),7);
        engine.with_context(|ctx|ctx.eval::<(),_>(r#"
            if(Date.now()!==1700000000001 || new Date().getTime()!==Date.now()) throw Error('clock disagreement');
            if(performance.now()!==1.25) throw Error('lost microseconds');
            if(Date()!==new Date().toString() || Date('ignored')!==Date()) throw Error('callable Date');
            if(new Date(undefined).getTime()===new Date().getTime()) throw Error('argument construction');
            if(Date.parse('2000-01-01T00:00:00Z')!==946684800000 || Date.UTC(2000,0,1)!==946684800000) throw Error('static APIs');
            if(new Date(123).getTime()!==123 || new Date().constructor!==Date || !(new Date() instanceof Date)) throw Error('constructor identity');
            class ChildDate extends Date {};
            const child=new ChildDate();
            if(!(child instanceof ChildDate) || child.getTime()!==Date.now()) throw Error('subclass construction');
            globalThis.original=Date.now();
        "#)).unwrap();
        clock.advance(Duration::from_micros(9750));
        engine.with_context(|ctx|ctx.eval::<(),_>("if(Date.now()!==original+10 || performance.now()!==11) throw Error('native advance not visible')")).unwrap();
    }
    #[test]
    fn seeded_random_replays_across_contexts_without_changing_microtasks() {
        let mut first=runtime(Arc::new(VirtualClock::new()),0);
        let mut second=runtime(Arc::new(VirtualClock::new()),0);
        let sample="JSON.stringify(Array.from({length:32},()=>Math.random()))";
        let left:String=first.with_context(|ctx|ctx.eval(sample)).unwrap();
        let right:String=second.with_context(|ctx|ctx.eval(sample)).unwrap();
        assert_eq!(left,right);
        let values:Vec<f64>=serde_json::from_str(&left).unwrap();
        assert!(values.iter().all(|value|(0.0..1.0).contains(value)));
        assert!(values.windows(2).any(|values|values[0]!=values[1]));
        first.with_context(|ctx|ctx.eval::<(),_>("globalThis.order=[]; queueMicrotask(()=>order.push('microtask')); order.push('entry')")).unwrap();
        assert!(first.pump_jobs().diagnostics.is_empty());
        let order:String=first.with_context(|ctx|ctx.eval("JSON.stringify(order)")).unwrap();
        assert_eq!(order,"[\"entry\",\"microtask\"]");
    }
    #[test]
    fn real_interrupt_stops_infinite_javascript_while_native_time_is_frozen() {
        let clock=Arc::new(VirtualClock::new());
        let mut engine=runtime(clock.clone(),1);
        let error=engine.with_context(|ctx|ctx.eval::<(),_>("for(;;){}" )).unwrap_err();
        assert_eq!(error.kind,DiagnosticKind::Interrupted);
        assert_eq!(clock.timestamp().since_origin(),Duration::ZERO);
    }
    #[test]
    fn crypto_routes_by_clock_mode_and_stays_independent_of_math_random() {
        // 1. Virtual mode produces pinned splitmix64-v1 vectors without shifting Math.random.
        let env_base = Environment::new(Arc::new(VirtualClock::new()), Some(1_700_000_000_000), 42);
        let mut eng_base = JsRuntime::new(RuntimeLimits::default()).unwrap();
        eng_base.with_context(|ctx| env_base.install(&ctx)).unwrap();
        let math_base: String = eng_base
            .with_context(|ctx| ctx.eval("JSON.stringify([Math.random(), Math.random()])"))
            .unwrap();

        let env_virt = Environment::new(Arc::new(VirtualClock::new()), Some(1_700_000_000_000), 42);
        let mut eng_virt = JsRuntime::new(RuntimeLimits::default()).unwrap();
        eng_virt.with_context(|ctx| env_virt.install(&ctx)).unwrap();
        let out: String = eng_virt
            .with_context(|ctx| {
                ctx.eval(
                    r#"
                    const b3 = [...crypto.getRandomValues(new Uint8Array(3))];
                    const b10 = [...crypto.getRandomValues(new Uint8Array(10))];
                    const uuid = crypto.randomUUID();
                    const math = [Math.random(), Math.random()];
                    JSON.stringify({ b3, b10, uuid, math })
                    "#,
                )
            })
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["b3"], json!([69, 201, 20]));
        assert_eq!(parsed["b10"], json!([221, 79, 254, 90, 229, 172, 38, 68, 147, 123]));
        assert_eq!(parsed["uuid"], "7fd11a1c-423b-4fa7-a058-2662b94b2209");
        assert_eq!(serde_json::to_string(&parsed["math"]).unwrap(), math_base);

        // Worker crypto seeds are deterministic, distinct per worker, and do not touch UI streams.
        let env_a = Environment::new(Arc::new(VirtualClock::new()), Some(1_700_000_000_000), 42);
        let env_b = Environment::new(Arc::new(VirtualClock::new()), Some(1_700_000_000_000), 42);
        let wa1 = env_a.next_worker_crypto_seed();
        let wa2 = env_a.next_worker_crypto_seed();
        let wb1 = env_b.next_worker_crypto_seed();
        let wb2 = env_b.next_worker_crypto_seed();
        assert_eq!((wa1, wa2), (wb1, wb2));
        assert_ne!(wa1, wa2);

        // 2. Wall-clock preview mode (epoch_ms: None) routes crypto to OS CSPRNG even with identical seed.
        let wall_a = Environment::new(Arc::new(VirtualClock::new()), None, 42);
        let wall_b = Environment::new(Arc::new(VirtualClock::new()), None, 42);
        let mut eng_wall_a = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let mut eng_wall_b = JsRuntime::new(RuntimeLimits::default()).unwrap();
        eng_wall_a.with_context(|ctx| wall_a.install(&ctx)).unwrap();
        eng_wall_b.with_context(|ctx| wall_b.install(&ctx)).unwrap();
        let uuid_wall_a: String = eng_wall_a.with_context(|ctx| ctx.eval("crypto.randomUUID()")).unwrap();
        let uuid_wall_b: String = eng_wall_b.with_context(|ctx| ctx.eval("crypto.randomUUID()")).unwrap();
        assert_ne!(uuid_wall_a, uuid_wall_b, "wall-clock preview must draw OS CSPRNG");
        assert_ne!(uuid_wall_a, "7fd11a1c-423b-4fa7-a058-2662b94b2209");
    }
}
