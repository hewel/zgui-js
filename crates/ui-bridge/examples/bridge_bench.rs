//! Headless Ibex bridge baselines. Run with `cargo run --release -p ui-bridge --example bridge_bench`.

use std::{
    cell::RefCell,
    env, fs,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use js_runtime::{
    JsRuntime, PendingException, RuntimeLimits,
    helpers::{get_prop, set_prop},
    js,
};
use serde_json::{Value, json};
use ui_bridge::{DispatchOutcome, HostPort, UiBridge, registry::NodeRegistry};
use zgui::{
    geom::{CssPx, DevicePx, Point, Rect, Size},
    view::{
        DiscardCommands, DomHandle, ElementName, EventControl, EventCx, HostHandle, NodeId,
        ObservedValue, UiState, stub::StubHost,
    },
    vocab::{DefaultAction, EventKind, Modifiers, Payload, Phase, PointerEvent, Timestamp},
};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

struct Options {
    warmup: usize,
    iters: usize,
    json: Option<PathBuf>,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut options = Self {
            warmup: 10,
            iters: 100,
            json: None,
        };
        let mut args = env::args().skip(1);
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .ok_or_else(|| format!("missing value for {flag}"))?;
            let count = || {
                value
                    .parse()
                    .map_err(|_| format!("invalid {flag}: {value}"))
            };
            match flag.as_str() {
                "--warmup" => options.warmup = count()?,
                "--iters" => options.iters = count()?,
                "--json" => options.json = Some(value.into()),
                _ => return Err(format!("unknown option: {flag}")),
            }
        }
        if options.iters == 0 {
            return Err("--iters must be positive".into());
        }
        Ok(options)
    }
}

struct Fixture {
    engine: Rc<RefCell<JsRuntime>>,
    bridge: Rc<UiBridge>,
    dom: Rc<DocumentDom>,
    host: Rc<StubHost>,
    root: NodeId,
}

impl Fixture {
    fn new(source: &str) -> Self {
        let dom = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
        let handle = DomHandle::from_rc(dom.clone());
        let root = handle.create_element(ElementName::new("control"));
        handle.insert(dom.root_node(), root, None);
        let host = Rc::new(StubHost::default());
        let engine = Rc::new(RefCell::new(
            JsRuntime::new(RuntimeLimits::default()).expect("create Ibex runtime"),
        ));
        let port = HostPort::synchronous(Rc::downgrade(&engine), |engine, step| {
            step.run_turn(engine.borrow_mut().turn(), |js, cb| {
                js.with_context(|ctx| cb.call(ctx))
            })
            .expect("dispatch bridge callback");
            DispatchOutcome::Executed
        });
        let bridge = UiBridge::new(
            NodeRegistry::new(handle, root, 1, 1, 1024),
            HostHandle::from_rc(host.clone()),
            port,
        );
        engine
            .borrow_mut()
            .with_context(|ctx| {
                bridge.install(ctx)?;
                let global = ctx.global();
                let node = bridge.root(ctx)?;
                set_prop(ctx, global, "root", node.into())
            })
            .expect("install bridge");
        bridge
            .run_turn(engine.borrow_mut().turn(), |_, js| {
                js.with_context(|ctx| ctx.eval(source, "bridge_bench.js").map(|_| ()))
            })
            .expect("initialize benchmark");
        Self {
            engine,
            bridge,
            dom,
            host,
            root,
        }
    }

    // Invoke an already compiled function, not an eval of the benchmark loop.
    fn call(&self, name: &str) -> i32 {
        self.bridge
            .run_turn(self.engine.borrow_mut().turn(), |_, js| {
                js.with_context(|ctx| {
                    let global = ctx.global();
                    let function =
                        js::Local::<js::Function>::try_from(get_prop(ctx, global, name)?)
                            .expect("benchmark function");
                    let result = function
                        .call(ctx, global.into(), &[])
                        .ok_or(PendingException)?;
                    Ok(result.int32_value(ctx).expect("integer benchmark result"))
                })
            })
            .unwrap_or_else(|err| panic!("{name}: {err}"))
    }

    fn callbacks(&self) -> Value {
        let metrics = self.engine.borrow().callback_metrics();
        json!({"active": metrics.active, "capacity": metrics.allocated,
               "high_water": metrics.high_water, "limit": metrics.limit})
    }

    fn measure(
        &self,
        options: &Options,
        name: &str,
        batch: u32,
        mut run: impl FnMut() -> i32,
        mut verify: impl FnMut(i32) -> i32,
    ) -> Value {
        let mut samples = Vec::with_capacity(options.iters);
        let mut checksum = None;
        let mut work = ui_bridge::WorkCounts::default();
        let before = self.callbacks();
        for measured in [false, true] {
            for _ in 0..if measured {
                options.iters
            } else {
                options.warmup
            } {
                let base = self.bridge.work_counts();
                let start = Instant::now();
                let result = run();
                let elapsed = start.elapsed();
                if measured {
                    samples.push(elapsed);
                    work.saturating_add_assign(self.bridge.work_counts().saturating_sub(base));
                }
                let actual = verify(result);
                assert_eq!(*checksum.get_or_insert(actual), actual, "{name} checksum");
            }
        }
        samples.sort_unstable();
        let percentile =
            |p: usize| samples[(options.iters * p).div_ceil(100) - 1].as_secs_f64() * 1e6;
        let (p50, p95) = (percentile(50), percentile(95));
        let calls = work.bridge_calls as f64 / options.iters as f64;
        let ns = |us| us * 1000.0 / f64::from(batch);
        println!(
            "{name:<26} {batch:>5} {p50:>11.2} {p95:>11.2} {:>12.1} {:>12.1} {calls:>7.1}",
            ns(p50),
            ns(p95)
        );
        json!({
            "batch": batch, "checksum": checksum, "p50_us": p50, "p95_us": p95,
            "per_op_ns": {"p50": ns(p50), "p95": ns(p95)},
            "bridge_calls_per_iteration": calls,
            "work_counts": {"bridge_calls": work.bridge_calls, "bridges_entered": work.bridges_entered,
                "docs_mutated": work.docs_mutated, "nodes_created": work.nodes_created,
                "nodes_removed": work.nodes_removed},
            "callback_metrics": {"before": before, "after": self.callbacks()}
        })
    }
}

fn bridge_calls(options: &Options) -> Value {
    let fx = Fixture::new(
        r#"
        const child = __zgui.createTextNode('sample');
        __zgui.insertNode(root, child, null);
        globalThis.is_text_node_branded = () => {
            let hits = 0;
            for (let i = 0; i < 1000; i++) if (__zgui.isTextNode(child)) hits++;
            return hits;
        };
        globalThis.get_parent_node = () => {
            let hits = 0;
            for (let i = 0; i < 1000; i++) if (__zgui.getParentNode(child) === root) hits++;
            return hits;
        };
        globalThis.set_property_id_bool = () => {
            for (let i = 0; i < 1000; i++) __zgui.setPropertyId(root, 9, (i & 1) !== 0);
            return 1000;
        };
        globalThis.set_property_named_bool = () => {
            for (let i = 0; i < 1000; i++) __zgui.setProperty(root, 'disabled', (i & 1) !== 0);
            return 1000;
        };
        __zgui.setProperty(root, 'disabled', true);
    "#,
    );
    let mut report = json!({});
    for name in [
        "is_text_node_branded",
        "set_property_id_bool",
        "set_property_named_bool",
        "get_parent_node",
    ] {
        report[name] = fx.measure(
            options,
            name,
            1000,
            || fx.call(name),
            |hits| {
                assert_eq!(hits, 1000, "{name}");
                assert!(fx.dom.ui_state(fx.root).contains(UiState::DISABLED));
                hits
            },
        );
        assert_eq!(report[name]["bridge_calls_per_iteration"], 1000.0);
        if name.starts_with("set_property") {
            assert_eq!(report[name]["work_counts"]["docs_mutated"], options.iters);
        }
    }
    report
}

fn event_dispatch_pointer(options: &Options) -> Value {
    let fx = Fixture::new(
        r#"
        let events = 0, samples = 0;
        __zgui.setProperty(root, 'onPointerMove', e => {
            samples += e.coalesced.length;
            if (++events % 2 === 0) e.preventDefault();
        });
        globalThis.checkEvents = () => {
            if (events !== 200 || samples !== 800) throw Error('pointer delivery');
            events = samples = 0;
            return 800;
        };
    "#,
    );
    let node = fx.root;
    let listener = {
        let index = fx.dom.index_of(node);
        let document = fx.dom.document();
        let store = document.store();
        store
            .columns()
            .listeners
            .get(store.key_of(index))
            .expect("root listeners")
            .iter()
            .find(|r| r.kind == EventKind::PointerMove)
            .expect("pointer listener")
            .id
    };
    let handler = fx.dom.handler(listener).expect("pointer handler");
    let pointer = PointerEvent::mouse(Point::new(CssPx(12.5), CssPx(30.0)));
    let samples =
        [1, 2, 3, 4].map(|ms| pointer.sample(Timestamp::from_origin(Duration::from_millis(ms))));
    let payload = Payload::Pointer(pointer);
    // Event methods consume native callback IDs faster than automatic major GC
    // reclaims them. Keep the collection cadence fixed across bridge versions.
    const GC_INTERVAL: usize = 10;
    let mut batches = 0_usize;
    let mut report = fx.measure(
        options,
        "event_dispatch_pointer",
        200,
        || {
            let mut prevented = 0;
            for _ in 0..200 {
                let control = EventControl::new();
                let mut sink = DiscardCommands;
                let mut cx = EventCx::<zgui::view::events::AnyEvent>::new(
                    EventKind::PointerMove,
                    node,
                    node,
                    Phase::Bubble,
                    Modifiers::NONE,
                    Timestamp::from_origin(Duration::from_millis(5)),
                    &payload,
                    &control,
                    &mut sink,
                )
                .with_samples(&samples);
                handler(&mut cx);
                prevented += i32::from(control.default_action() == DefaultAction::Prevented);
            }
            prevented
        },
        |prevented| {
            assert_eq!(prevented, 100);
            let checksum = fx.call("checkEvents");
            batches += 1;
            if batches.is_multiple_of(GC_INTERVAL) {
                fx.engine
                    .borrow_mut()
                    .collect_memory_usage_bytes()
                    .expect("collect between batches");
            }
            checksum
        },
    );
    report["untimed_gc_interval_batches"] = json!(GC_INTERVAL);
    report
}

fn geometry_delivery(options: &Options) -> Value {
    let fx = Fixture::new(
        r#"
        const sections = [];
        let sum = 0;
        for (let i = 0; i < 32; i++) {
            const node = __zgui.createElement('box');
            __zgui.insertNode(root, node, null);
            sections.push(node);
            __zgui.observeGeometry(node, 'borderBox', box => { sum += box.y + box.width; });
            __zgui.observeGeometry(node, 'borderSize', size => { sum += size.width; });
        }
        globalThis.checkGeometry = () => { const value = sum; sum = 0; return value; };
        globalThis.readSectionPlacement = () => {
            let total = 0;
            for (const section of sections) {
                const borderY = __zgui.getWindowRect(section).y;
                const scroller = __zgui.getLayoutMetrics(root);
                const metrics = __zgui.getLayoutMetrics(section);
                total += borderY + (metrics.border.top + metrics.padding.top) - scroller.contentBox.y;
            }
            return total;
        };
        globalThis.sectionPlacementNative = () => {
            let total = 0;
            for (const section of sections) {
                total += __zgui.getSectionPlacement(root, section).offset;
            }
            return total;
        };
    "#,
    );
    let nodes = fx.dom.children(fx.root);
    let rect = |y, height| {
        Rect::new(
            Point::new(DevicePx(0.0), DevicePx(y)),
            Size::new(DevicePx(320.0), DevicePx(height)),
        )
    };
    fx.host.set_border_box(fx.root, rect(10.0, 600.0));
    for (i, &node) in nodes.iter().enumerate() {
        fx.host
            .set_border_box(node, rect(10.0 + i as f32 * 40.0, 40.0));
    }
    let mut report = json!({});
    for (name, expected) in [("borderBox", 32 * 320 + 496), ("borderSize", 32 * 320)] {
        // Change height every iteration so DocumentDom never deduplicates a delivery.
        let batches = [40.0, 41.0].map(|height| {
            nodes
                .iter()
                .enumerate()
                .map(|(i, &node)| {
                    let bounds = rect(i as f32, height);
                    let value = if name == "borderBox" {
                        ObservedValue::BorderBox(bounds)
                    } else {
                        ObservedValue::BorderSize(bounds.size)
                    };
                    (node, value)
                })
                .collect::<Vec<_>>()
        });
        let mut index = 0;
        report[name] = fx.measure(
            options,
            name,
            32,
            || {
                index ^= 1;
                for &(node, value) in &batches[index] {
                    fx.dom.deliver(node, value);
                }
                expected
            },
            |expected| {
                let sum = fx.call("checkGeometry");
                assert_eq!(sum, expected, "{name}");
                sum
            },
        );
    }
    for (name, function) in [
        ("readSectionPlacement", "readSectionPlacement"),
        ("section_placement_native_x32", "sectionPlacementNative"),
    ] {
        report[name] = fx.measure(
            options,
            name,
            32,
            || fx.call(function),
            |sum| {
                assert_eq!(sum, 496 * 40);
                sum
            },
        );
    }
    let native = &report["section_placement_native_x32"];
    assert_eq!(
        native["checksum"],
        report["readSectionPlacement"]["checksum"]
    );
    assert_eq!(native["bridge_calls_per_iteration"], 32.0);
    report
}

fn tree_order(options: &Options, count: i32) -> (Value, Value) {
    let fx = Fixture::new(&format!(
        "const count = {count};\n{}",
        r#"
        const ordered = [];
        for (let g = 0; g < 8; g++) {
            const group = __zgui.createElement('column');
            __zgui.insertNode(root, group, null);
            for (let i = 0; i < count / 8; i++) {
                const child = __zgui.createElement('control');
                __zgui.insertNode(group, child, null);
                ordered.push(child);
            }
        }
        const arr = ordered.slice();
        let seed = 12345, sorted;
        for (let i = count - 1; i > 0; i--) {
            seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
            const j = seed % (i + 1);
            const tmp = arr[i]; arr[i] = arr[j]; arr[j] = tmp;
        }
        globalThis.sortTree = () => {
            sorted = arr.slice().sort((a, b) => __zgui.precedes(a, b) ? -1 : __zgui.precedes(b, a) ? 1 : 0);
            return sorted.length;
        };
        globalThis.sortTreeNative = () => {
            const indices = __zgui.sortNodesInTreeOrder(arr);
            sorted = Array.from(indices, i => arr[i]);
            return sorted.length;
        };
        globalThis.checkTree = () => {
            let hash = 0;
            for (let i = 0; i < count; i++) {
                if (sorted[i] !== ordered[i]) throw Error('tree order at ' + i);
                hash = (Math.imul(hash, 31) + i) | 0;
            }
            return hash;
        };
    "#
    ));
    let mut order = vec![fx.root];
    for group in fx.dom.children(fx.root) {
        order.push(group);
        order.extend(fx.dom.children(group));
    }
    fx.host.set_tree_order(order);
    let measure = |name: &str, function: &str| {
        fx.measure(
            options,
            name,
            1,
            || fx.call(function),
            |len| {
                assert_eq!(len, count);
                fx.call("checkTree")
            },
        )
    };
    let before = measure(&format!("tree_order_precedes_{count}"), "sortTree");
    let after = measure(&format!("tree_order_native_k{count}"), "sortTreeNative");
    assert_eq!(before["checksum"], after["checksum"]);
    assert_eq!(after["bridge_calls_per_iteration"], 1.0);
    (before, after)
}

fn numeric_sort(options: &Options) -> Value {
    // Keep the input and checksum in sync with tools/ibex-bench/compute.mjs.
    let fx = Fixture::new(
        r#"
        const rows = Array.from({length: 50000}, (_, id) => {
            const key = Math.imul(id, 2654435761) >>> 0;
            return {id, title: 'Workspace ' + id, owner: 'team-' + (id % 37),
                archived: id % 5 === 0, priority: key % 7, updated: key >>> 12};
        });
        const filterRows = () => rows.filter(row => !row.archived && row.priority >= 2);
        let visible, indices, reference;
        globalThis.comparator_objects_50k = () => {
            visible = filterRows();
            visible.sort((a, b) => b.priority - a.priority || b.updated - a.updated || a.id - b.id);
            indices = null;
            return visible.length;
        };
        // Integer path of sortVirtualIndices. All three digits vary on this dataset.
        function radix(keys) {
            const n = keys.length;
            const hist = [new Uint32Array(2048), new Uint32Array(2048), new Uint32Array(2048)];
            for (let i = 0; i < n; i++) {
                const k = keys[i];
                hist[0][k & 2047]++;
                hist[1][(k >>> 11) & 2047]++;
                hist[2][k >>> 22]++;
            }
            const out = new Uint32Array(n), tmp = new Uint32Array(n);
            let src = null;
            for (let p = 0; p < 3; p++) {
                const h = hist[p], shift = p * 11, dst = p === 1 ? tmp : out;
                let offset = 0;
                for (let b = 0; b < h.length; b++) {
                    const size = h[b]; h[b] = offset; offset += size;
                }
                for (let i = 0; i < n; i++) {
                    const id = src === null ? i : src[i];
                    const b = (keys[id] >>> shift) & 2047;
                    dst[h[b]++] = id;
                }
                src = dst;
            }
            return out;
        }
        globalThis.radix_packed_keys_50k = () => {
            visible = filterRows();
            const raw = new Float64Array(visible.length);
            let max = -Infinity;
            for (let i = 0; i < visible.length; i++) {
                const row = visible[i];
                // updated occupies 20 bits; stable passes retain ascending id on ties.
                const key = row.priority * 1048576 + row.updated;
                raw[i] = key;
                if (key > max) max = key;
            }
            const keys = new Uint32Array(raw.length);
            for (let i = 0; i < raw.length; i++) keys[i] = max - raw[i];
            indices = radix(keys);
            return indices.length;
        };
        let packed;
        globalThis.native_packed_keys_50k = () => {
            visible = filterRows();
            packed = new Float64Array(visible.length);
            for (let i = 0; i < visible.length; i++) {
                const row = visible[i];
                packed[i] = row.priority * 1048576 + row.updated;
            }
            return native_sort_only_50k();
        };
        globalThis.native_sort_only_50k = () => {
            indices = __zgui.sortNumericIndices(packed.length, packed, true);
            return indices.length;
        };
        globalThis.checkIds = () => {
            if (!reference) reference = visible.map(row => row.id);
            let hash = 0;
            for (let i = 0; i < visible.length; i++) {
                const id = visible[indices === null ? i : indices[i]].id;
                if (id !== reference[i]) throw Error('sorted id at ' + i);
                hash = (Math.imul(hash, 31) + id) | 0;
            }
            return hash;
        };
    "#,
    );
    let key = |id: u32| id.wrapping_mul(2_654_435_761);
    let mut ids: Vec<_> = (0..50_000)
        .filter(|&id| id % 5 != 0 && key(id) % 7 >= 2)
        .collect();
    ids.sort_unstable_by_key(|&id| (6 - key(id) % 7, !(key(id) >> 12), id));
    let expected = ids.iter().fold(0_i32, |hash, &id| {
        hash.wrapping_mul(31).wrapping_add(id as i32)
    });
    let mut report = json!({"visible_rows": ids.len()});
    assert_eq!(expected, -1_312_565_648);
    for name in [
        "comparator_objects_50k",
        "radix_packed_keys_50k",
        "native_packed_keys_50k",
        "native_sort_only_50k",
    ] {
        report[name] = fx.measure(
            options,
            name,
            1,
            || fx.call(name),
            |len| {
                assert_eq!(len as usize, ids.len());
                let hash = fx.call("checkIds");
                assert_eq!(hash, expected, "{name}");
                hash
            },
        );
    }
    report
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse()?;
    println!(
        "{:<26} {:>5} {:>11} {:>11} {:>12} {:>12} {:>7}",
        "case", "batch", "p50 us", "p95 us", "p50 ns/op", "p95 ns/op", "calls/i"
    );
    let (before32, after32) = tree_order(&options, 32);
    let (before128, after128) = tree_order(&options, 128);
    let report = json!({
        "warmup": options.warmup, "iters": options.iters,
        "work_counts_scope": "measured iterations only, excluding verification",
        "bridge_calls": bridge_calls(&options),
        "event_dispatch_pointer": event_dispatch_pointer(&options),
        "geometry_delivery": geometry_delivery(&options),
        "tree_order_precedes": {"32": before32, "128": before128},
        "tree_order_native_k32": after32,
        "tree_order_native_k128": after128,
        "numeric_sort_50k": numeric_sort(&options),
    });
    if let Some(path) = options.json {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_string_pretty(&report)?)?;
    }
    Ok(())
}
